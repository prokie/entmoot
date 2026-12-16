//! Chat composer focus, mentions, uploads, clipboard paste, and inline image/viewer tests.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use entmoot_client_core::{ClientCommand, ClientUpdate, MessagePage};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{
    AttachmentInfo, ChannelInfo, ChannelKind, ListMessagesResponse, UserInfo,
};
use iced::window;
use tokio::sync::mpsc;

use super::{blob, connected_app, core_update, sent_commands, text_input_paths};
use crate::attachments::SaveState;
use crate::message::Arrow;
use crate::{EntmootApp, MentionKey, Message, emoji};

#[test]
fn sending_while_files_upload_sends_once_they_finish() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let started = |upload_id| {
        core_update(ClientUpdate::UploadStarted {
            upload_id,
            channel_id: "general".into(),
            filename: format!("{upload_id}.png"),
            size_bytes: 100,
        })
    };
    let queued = |app: &EntmootApp| app.connected.as_ref().unwrap().send_after_uploads.clone();
    sent_commands(&mut rx);

    // Enter while the image uploads queues the message.
    let _ = app.update(started(1));
    let _ = app.update(Message::ChatDraftChanged("look".into()));
    let _ = app.update(Message::SendChat);
    assert_eq!(queued(&app), Some("general".into()));
    let _ = app.view(app.main_window);
    assert!(sent_commands(&mut rx).is_empty());

    let _ = app.update(core_update(ClientUpdate::UploadFinished {
        upload_id: 1,
        hash: blob(1),
    }));
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::SendMessage { content, attachments, .. }]
                if content == "look" && attachments.len() == 1
        ),
        "{sent:?}"
    );
    assert_eq!(queued(&app), None);

    // A failed upload cancels the queued message, leaving the failure in the composer.
    let _ = app.update(started(2));
    let _ = app.update(started(3));
    let _ = app.update(Message::SendChat);
    let _ = app.update(core_update(ClientUpdate::UploadFailed {
        upload_id: 2,
        error: "too large".into(),
    }));
    let _ = app.update(core_update(ClientUpdate::UploadFinished {
        upload_id: 3,
        hash: blob(3),
    }));
    assert!(sent_commands(&mut rx).is_empty());
    assert_eq!(queued(&app), None);
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(conn.uploads.for_channel("general").len(), 2);
}

#[test]
fn the_composer_keeps_its_focus_as_things_appear_around_it() {
    let mut app = connected_app();
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![UserInfo {
        id: "bob".into(),
        display_name: "Bob".into(),
        ..UserInfo::default()
    }])));
    let composer = text_input_paths(&app);
    assert_eq!(composer.len(), 1);

    let steps = [
        Message::ChatDraftChanged("@".into()),
        Message::CopyInvitePressed("entmoot://invite".into()),
        Message::FilesHovered(app.main_window),
        core_update(ClientUpdate::UploadStarted {
            upload_id: 1,
            channel_id: "general".into(),
            filename: "a.png".into(),
            size_bytes: 1,
        }),
        Message::StartReply {
            channel_id: "general".into(),
            message_id: "m1".into(),
            author_name: "Bob".into(),
            snippet: "hi".into(),
        },
    ];
    for step in steps {
        let label = format!("{step:?}");
        let _ = app.update(step);
        assert_eq!(text_input_paths(&app), composer, "after {label}");
    }
    let conn = app.connected.as_ref().unwrap();
    assert!(conn.mention_suggestions().is_some() && app.status_toast.is_some());
}

#[test]
fn mentions_are_completed_in_the_composer_and_sent_as_tokens() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let user = |id: &str, name: &str| UserInfo {
        id: id.into(),
        display_name: name.into(),
        online: true,
        ..UserInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![
        user("a1", "Alex"),
        user("a2", "Alex"),
        user("b", "Bea"),
    ])));
    sent_commands(&mut rx);
    let suggested = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .mention_suggestions()
            .map(|(_, found)| found.iter().map(|u| u.id.clone()).collect::<Vec<_>>())
    };
    let draft = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .chat
            .draft("general")
            .to_string()
    };

    let _ = app.update(Message::ChatDraftChanged("hi @al".into()));
    assert_eq!(suggested(&app), Some(vec!["a1".into(), "a2".into()]));
    let _ = app.view(app.main_window);

    // Down, then Enter picks the second Alex instead of sending.
    let _ = app.update(Message::ArrowKey(Arrow::Down));
    let _ = app.update(Message::SendChat);
    assert_eq!(draft(&app), "hi @Alex ");
    assert!(sent_commands(&mut rx).is_empty());
    assert_eq!(suggested(&app), None);

    // Esc hides the suggestions until the draft changes; Tab picks too.
    let _ = app.update(Message::ChatDraftChanged("hi @Alex and @b".into()));
    let _ = app.update(Message::EscapePressed { captured: true });
    assert_eq!(suggested(&app), None);
    let _ = app.update(Message::ChatDraftChanged("hi @Alex and @be".into()));
    let _ = app.update(Message::MentionKey(MentionKey::Accept));
    assert_eq!(draft(&app), "hi @Alex and @Bea ");

    let _ = app.update(Message::SendChat);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::SendMessage { content, .. }] if content == "hi <@a2> and <@b>"
        ),
        "{sent:?}"
    );

    // Editing shows names and keeps whom they mention.
    let _ = app.update(Message::StartEdit {
        message_id: "m1".into(),
        content: "hi <@a2> and <@b>".into(),
    });
    let editing = app.connected.as_ref().unwrap().chat.editing.clone();
    assert_eq!(editing.unwrap().draft, "hi @Alex and @Bea");
    let _ = app.update(Message::SubmitEdit);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::EditMessage { content, .. }] if content == "hi <@a2> and <@b>"
        ),
        "{sent:?}"
    );
}

#[test]
fn uploads_wait_in_the_composer_and_are_sent_with_the_message() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let started = |upload_id, filename: &str| {
        core_update(ClientUpdate::UploadStarted {
            upload_id,
            channel_id: "general".into(),
            filename: filename.into(),
            size_bytes: 100,
        })
    };
    let _ = app.update(started(1, "notes.txt"));
    let _ = app.update(started(2, "huge.iso"));
    let _ = app.update(core_update(ClientUpdate::UploadProgress {
        upload_id: 1,
        sent_bytes: 40,
    }));
    let _ = app.view(app.main_window);
    sent_commands(&mut rx);

    // Nothing is sent while an upload is running.
    let _ = app.update(Message::SendChat);
    assert!(sent_commands(&mut rx).is_empty());

    // A failed upload is left out; a message may be only attachments.
    let _ = app.update(core_update(ClientUpdate::UploadFinished {
        upload_id: 1,
        hash: blob(1),
    }));
    let _ = app.update(core_update(ClientUpdate::UploadFailed {
        upload_id: 2,
        error: "too large".into(),
    }));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SendChat);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::SendMessage { channel_id, content, attachments, .. }]
                if channel_id == "general"
                    && content.is_empty()
                    && attachments.len() == 1
                    && attachments[0].blake3_hash == blob(1).to_string()
                    && attachments[0].filename == "notes.txt"
        ),
        "{sent:?}"
    );
    let conn = app.connected.as_ref().unwrap();
    assert!(conn.uploads.for_channel("general").is_empty());

    // Removing an upload in progress cancels it; past ten files, more are cancelled.
    let _ = app.update(started(3, "a.txt"));
    let _ = app.update(Message::RemoveUpload(3));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CancelUpload { upload_id: 3 }]
    ));
    for id in 10..21 {
        let _ = app.update(started(id, "many.txt"));
    }
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CancelUpload { upload_id: 20 }]
    ));
    assert!(app.error_banner.is_some());
}

#[test]
fn pasted_files_are_attached_without_their_text() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let _ = app.update(Message::SelectTextChannel("general".into()));
    let _ = app.update(Message::ChatDraftChanged("see ".into()));
    sent_commands(&mut rx);
    let draft = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .chat
            .draft("general")
            .to_string()
    };
    let pasted = || {
        core_update(ClientUpdate::FilesPasted {
            channel_id: "general".into(),
            paths: vec![PathBuf::from("/tmp/a.txt")],
        })
    };
    let attached = |sent: &[ClientCommand]| {
        matches!(
            sent,
            [ClientCommand::AttachFiles { channel_id, paths }]
                if channel_id == "general" && paths == &[PathBuf::from("/tmp/a.txt")]
        )
    };

    // A file manager also put the path on the clipboard as text: it leaves the draft.
    let _ = app.update(Message::ChatDraftPasted("see /tmp/a.txt".into()));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::AttachClipboard { channel_id }] if channel_id == "general"
    ));
    let _ = app.update(pasted());
    assert!(attached(&sent_commands(&mut rx)));
    assert_eq!(draft(&app), "see ");

    // Text typed after the paste stays.
    let _ = app.update(Message::ChatDraftPasted("see /tmp/a.txt".into()));
    let _ = app.update(Message::ChatDraftChanged("see /tmp/a.txt!".into()));
    let _ = app.update(pasted());
    assert_eq!(draft(&app), "see /tmp/a.txt!");

    // Text pasted earlier stays when files are pasted outside the composer.
    let _ = app.update(Message::ChatDraftPasted("pasted text".into()));
    let _ = app.update(Message::PasteShortcut);
    sent_commands(&mut rx);
    let _ = app.update(pasted());
    assert!(attached(&sent_commands(&mut rx)));
    assert_eq!(draft(&app), "pasted text");
}

#[test]
fn thumbnails_load_for_the_open_channel_and_full_images_for_the_viewer() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let photo = AttachmentInfo {
        id: "a1".into(),
        blob_hash: blob(1).to_string(),
        filename: "photo.jpg".into(),
        mime_type: "image/jpeg".into(),
        size_bytes: 3_000_000,
        width: Some(4000),
        height: Some(3000),
        thumb_hash: Some(blob(2).to_string()),
    };
    let notes = AttachmentInfo {
        id: "a2".into(),
        blob_hash: blob(3).to_string(),
        filename: "notes.txt".into(),
        mime_type: "text/plain".into(),
        size_bytes: 12,
        ..AttachmentInfo::default()
    };
    sent_commands(&mut rx);
    let _ = app.update(core_update(ClientUpdate::MessagesLoaded {
        channel_id: "general".into(),
        page: MessagePage::Newest,
        result: Ok(ListMessagesResponse {
            messages: vec![entmoot_proto::wire::ChatMessage {
                id: "m1".into(),
                channel_id: "general".into(),
                attachments: vec![photo.clone(), notes.clone()],
                ..Default::default()
            }],
            ..ListMessagesResponse::default()
        }),
    }));
    let load_requests = |sent: Vec<ClientCommand>| -> Vec<BlobHash> {
        sent.into_iter()
            .filter_map(|cmd| match cmd {
                ClientCommand::LoadImage { hash } => Some(hash),
                _ => None,
            })
            .collect()
    };
    // Only the image's thumbnail is fetched, once.
    assert_eq!(load_requests(sent_commands(&mut rx)), vec![blob(2)]);
    let _ = app.view(app.main_window);
    let image = |delays_ms: &[u64]| entmoot_client_core::DecodedImage {
        width: 1,
        height: 1,
        frames: delays_ms
            .iter()
            .map(|ms| entmoot_client_core::ImageFrame {
                rgba: vec![0u8; 4].into(),
                delay: Duration::from_millis(*ms),
            })
            .collect(),
    };
    // An animated thumbnail plays inline, and an animated full image in the viewer.
    let _ = app.update(core_update(ClientUpdate::ImageLoaded {
        hash: blob(2),
        result: Ok(image(&[0, 80])),
    }));
    let tick = |app: &EntmootApp| app.connected.as_ref().unwrap().images.tick_interval();
    assert_eq!(tick(&app), Some(Duration::from_millis(80)));
    let _ = app.view(app.main_window);

    let _ = app.update(Message::OpenImageViewer(Box::new(photo)));
    assert_eq!(load_requests(sent_commands(&mut rx)), vec![blob(1)]);
    let _ = app.view(app.main_window);
    let _ = app.update(core_update(ClientUpdate::ImageLoaded {
        hash: blob(1),
        result: Ok(image(&[40, 60])),
    }));
    assert_eq!(tick(&app), Some(Duration::from_millis(40)));
    let later = Instant::now() + Duration::from_millis(50);
    let _ = app.update(Message::AnimationTick(later));
    assert_eq!(app.connected.as_ref().unwrap().animation_now, later);
    let _ = app.view(app.main_window);

    // Animations pause while no window has focus, wherever focus moves first.
    let popout = window::Id::unique();
    let _ = app.update(Message::WindowFocusChanged(popout, true));
    let _ = app.update(Message::WindowFocusChanged(app.main_window, false));
    assert!(!app.focused_windows.is_empty());
    let _ = app.update(Message::WindowFocusChanged(popout, false));
    assert!(app.focused_windows.is_empty());

    // Closing the viewer frees the full image but keeps the thumbnail.
    let _ = app.update(Message::CloseImageViewer);
    let conn = app.connected.as_ref().unwrap();
    assert!(conn.image_viewer.is_none());
    assert!(conn.images.get(&blob(1)).is_none());
    assert!(conn.images.get(&blob(2)).is_some());

    // Saving reports progress and where the file went.
    let _ = app.update(Message::SaveTargetChosen(
        Box::new(notes),
        Some(PathBuf::from("/tmp/notes.txt")),
    ));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SaveAttachment { attachment_id, .. }] if attachment_id == "a2"
    ));
    let _ = app.update(core_update(ClientUpdate::SaveFinished {
        attachment_id: "a2".into(),
        path: PathBuf::from("/tmp/notes.txt"),
    }));
    let _ = app.view(app.main_window);
    assert_eq!(
        app.connected.as_ref().unwrap().saves.get("a2"),
        Some(&SaveState::Saved(PathBuf::from("/tmp/notes.txt")))
    );
}

#[test]
fn the_emoji_picker_writes_emoji_and_reacts_to_messages() {
    use entmoot_proto::wire::{
        ChatEvent, ChatMessage, MessageDeleted, ReactionSummary, chat_event,
    };

    use crate::emoji::EmojiTab;
    use crate::{EmojiPicker, EmojiTarget, ServerSettingsPage};

    fn picker(app: &EntmootApp) -> Option<&EmojiPicker> {
        app.connected.as_ref()?.emoji_picker.as_ref()
    }
    let draft = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .chat
            .draft("general")
            .to_owned()
    };
    let palette = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .chat
            .reaction_picker_for
            .clone()
    };

    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    app.connected.as_mut().unwrap().self_user.id = "me".into();
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let _ = app.update(core_update(ClientUpdate::MessagesLoaded {
        channel_id: "general".into(),
        page: MessagePage::Newest,
        result: Ok(ListMessagesResponse {
            messages: vec![ChatMessage {
                id: "m1".into(),
                channel_id: "general".into(),
                author_id: "olive".into(),
                content: "hi".into(),
                reactions: vec![ReactionSummary {
                    emoji: "🦆".into(),
                    user_ids: vec!["me".into()],
                }],
                ..ChatMessage::default()
            }],
            ..ListMessagesResponse::default()
        }),
    }));
    sent_commands(&mut rx);
    let composer = || Message::ToggleEmojiPicker(EmojiTarget::Composer("general".into()));

    // The composer's emoji button toggles the picker; a picked emoji (here the first a search
    // finds) ends the message being written.
    let _ = app.update(Message::ChatDraftChanged("nice ".into()));
    let _ = app.update(composer());
    assert!(picker(&app).is_some());
    let _ = app.update(composer());
    assert!(picker(&app).is_none());
    let _ = app.update(composer());
    let _ = app.update(Message::EmojiSearchChanged("duck".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SubmitEmojiSearch);
    assert_eq!(draft(&app), "nice 🦆");
    assert!(picker(&app).is_none());
    assert!(sent_commands(&mut rx).is_empty());

    // The arrow keys move the highlight, as hovering does, for Enter to pick; a new search
    // starts over at its first emoji. Up and down leave the mention suggestions alone.
    let _ = app.update(composer());
    let _ = app.update(Message::EmojiSearchChanged("dog".into()));
    let _ = app.update(Message::ArrowKey(Arrow::Right));
    let _ = app.update(Message::ArrowKey(Arrow::Right));
    let _ = app.update(Message::ArrowKey(Arrow::Left));
    assert_eq!(picker(&app).unwrap().highlighted, 1);
    let _ = app.update(Message::EmojiHighlighted(2));
    let _ = app.update(Message::EmojiSearchChanged("dog ".into()));
    assert_eq!(picker(&app).unwrap().highlighted, 0);
    let _ = app.update(Message::ArrowKey(Arrow::Right));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SubmitEmojiSearch);
    assert_eq!(draft(&app), format!("nice 🦆{}", emoji::search("dog")[1]));
    assert!(picker(&app).is_none());

    // Moving down past the rows shown scrolls the grid; a new tab is back at its top.
    let _ = app.update(composer());
    let smileys = EmojiTab::Group(emojis::Group::SmileysAndEmotion);
    let _ = app.update(Message::EmojiTabPicked(smileys));
    for _ in 0..5 {
        let _ = app.update(Message::ArrowKey(Arrow::Down));
    }
    assert_eq!(picker(&app).unwrap().scroll_y, 0.0, "six rows show");
    let _ = app.update(Message::ArrowKey(Arrow::Down));
    assert_eq!(picker(&app).unwrap().highlighted, 6 * emoji::GRID_COLUMNS);
    assert!(picker(&app).unwrap().scroll_y > 0.0);
    let _ = app.update(Message::EmojiTabPicked(smileys));
    assert_eq!(picker(&app).unwrap().scroll_y, 0.0);

    // Clicking outside it closes it, as does Esc that the search field takes.
    let _ = app.update(Message::CloseEmojiPicker);
    assert!(picker(&app).is_none());
    let _ = app.update(composer());
    let _ = app.update(Message::EscapePressed { captured: true });
    assert!(picker(&app).is_none());
    assert_eq!(draft(&app), format!("nice 🦆{}", emoji::search("dog")[1]));

    // Opening Server Settings in place of the chat closes it.
    let _ = app.update(composer());
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    assert!(picker(&app).is_none());
    let _ = app.update(Message::CloseServerSettings);

    // The quick reactions' last button opens every emoji to react with; a picked one is sent,
    // and closes both.
    let react = || Message::ToggleEmojiPicker(EmojiTarget::Reaction("m1".into()));
    let _ = app.update(Message::ToggleReactionPicker("m1".into()));
    let _ = app.update(react());
    let _ = app.view(app.main_window);
    let _ = app.update(Message::PickEmoji("🎉".into()));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::ToggleReaction { message_id, emoji }]
            if message_id == "m1" && emoji == "🎉"
    ));
    assert!(picker(&app).is_none());
    assert_eq!(palette(&app), None);

    // Closing the quick reactions closes the picker with them.
    let _ = app.update(Message::ToggleReactionPicker("m1".into()));
    let _ = app.update(react());
    let _ = app.update(Message::ToggleReactionPicker("m1".into()));
    assert!(picker(&app).is_none());

    // So does deleting the message.
    let _ = app.update(Message::ToggleReactionPicker("m1".into()));
    let _ = app.update(react());
    assert!(picker(&app).is_some());
    let _ = app.update(core_update(ClientUpdate::ChatEvent(ChatEvent {
        event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
            message_id: "m1".into(),
            channel_id: "general".into(),
        })),
    })));
    assert!(picker(&app).is_none());
    assert!(sent_commands(&mut rx).is_empty());
}

#[test]
fn messages_can_be_copied_via_menu_and_links_render_and_handle_clicks() {
    use entmoot_proto::wire::{ChatEvent, ChatMessage, MessageDeleted, chat_event};
    use iced::keyboard::{self, Key, Modifiers};

    let mut app = connected_app();
    app.connected.as_mut().unwrap().self_user.id = "me".into();
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let _ = app.update(core_update(ClientUpdate::MessagesLoaded {
        channel_id: "general".into(),
        page: MessagePage::Newest,
        result: Ok(ListMessagesResponse {
            messages: vec![ChatMessage {
                id: "m1".into(),
                channel_id: "general".into(),
                author_id: "bob".into(),
                author_name: "Bob".into(),
                content: "Check https://example.com and [docs](https://docs.rs)".into(),
                ..ChatMessage::default()
            }],
            ..ListMessagesResponse::default()
        }),
    }));

    // Rendering a message with bare and Markdown links succeeds.
    let _ = app.view(app.main_window);

    // Opening the right-click context menu on another user's message and copying closes it and
    // shows the clipboard toast.
    let _ = app.update(Message::OpenMessageMenu("m1".into()));
    assert_eq!(
        app.connected.as_ref().unwrap().chat.message_menu.as_deref(),
        Some("m1")
    );
    let _ = app.view(app.main_window);

    let _ = app.update(Message::CopyMessageText(
        "Check https://example.com and [docs](https://docs.rs)".into(),
    ));
    assert!(app.connected.as_ref().unwrap().chat.message_menu.is_none());
    assert_eq!(
        app.status_toast.as_ref().map(|t| t.text.as_str()),
        Some("Message copied to clipboard")
    );

    // Esc closes an open message context menu.
    let _ = app.update(Message::OpenMessageMenu("m1".into()));
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: Key::Named(keyboard::key::Named::Escape),
        modified_key: Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    assert!(app.connected.as_ref().unwrap().chat.message_menu.is_none());

    // Deleting the message also clears its open context menu.
    let _ = app.update(Message::OpenMessageMenu("m1".into()));
    let _ = app.update(core_update(ClientUpdate::ChatEvent(ChatEvent {
        event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
            message_id: "m1".into(),
            channel_id: "general".into(),
        })),
    })));
    assert!(app.connected.as_ref().unwrap().chat.message_menu.is_none());

    // Clicking a mention link is ignored; a non-http link is copied safely; a failed browser open
    // falls back to copying with a toast.
    app.status_toast = None;
    let _ = app.update(Message::MarkdownLinkClicked("entmoot-mention:bob".into()));
    assert!(app.status_toast.is_none());

    let _ = app.update(Message::MarkdownLinkClicked(
        "entmoot://host:4433#fp=abc".into(),
    ));
    assert_eq!(
        app.status_toast.as_ref().map(|t| t.text.as_str()),
        Some("Copied link: entmoot://host:4433#fp=abc")
    );

    let _ = app.update(Message::LinkOpenResult {
        url: "https://example.com".into(),
        error: Some("no browser".into()),
    });
    assert_eq!(
        app.status_toast.as_ref().map(|t| t.text.as_str()),
        Some("Could not open link; copied to clipboard")
    );
}

#[test]
fn chat_text_selection_tracks_owner_copies_and_clears_on_escape_edit_and_delete() {
    use entmoot_proto::wire::{ChatEvent, ChatMessage, MessageDeleted, chat_event};
    use iced::keyboard::{self, Key, Modifiers};

    use crate::chat::{ChatSelection, SelectionBlock};

    let mut app = connected_app();
    app.connected.as_mut().unwrap().self_user.id = "me".into();
    let general = ChannelInfo {
        id: "general".into(),
        name: "general".into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
    let _ = app.update(core_update(ClientUpdate::MessagesLoaded {
        channel_id: "general".into(),
        page: MessagePage::Newest,
        result: Ok(ListMessagesResponse {
            messages: vec![
                ChatMessage {
                    id: "m1".into(),
                    channel_id: "general".into(),
                    author_id: "bob".into(),
                    author_name: "Bob".into(),
                    content: "# Heading\n\nParagraph with https://example.com".into(),
                    ..ChatMessage::default()
                },
                ChatMessage {
                    id: "m2".into(),
                    channel_id: "general".into(),
                    author_id: "bob".into(),
                    author_name: "Bob".into(),
                    content: "Second message".into(),
                    ..ChatMessage::default()
                },
            ],
            ..ListMessagesResponse::default()
        }),
    }));

    let block_a = SelectionBlock {
        message_id: "m1".into(),
        block_index: 1,
    };
    let block_b = SelectionBlock {
        message_id: "m2".into(),
        block_index: 0,
    };

    // Selecting in block_a stores selection; rendering with active selection and context menu works.
    let _ = app.update(Message::ChatSelectionChanged {
        block: block_a.clone(),
        text: Some("Paragraph".into()),
    });
    assert_eq!(
        app.connected.as_ref().unwrap().chat.selection,
        Some(ChatSelection {
            block: block_a.clone(),
            text: "Paragraph".into(),
        })
    );
    let _ = app.update(Message::OpenMessageMenu("m1".into()));
    let _ = app.view(app.main_window);

    // Copying selection closes the menu and shows the toast.
    let _ = app.update(Message::CopySelection("Paragraph".into()));
    assert!(app.connected.as_ref().unwrap().chat.message_menu.is_none());
    assert_eq!(
        app.status_toast.as_ref().map(|t| t.text.as_str()),
        Some("Selection copied to clipboard")
    );

    // Selecting in block_b replaces block_a, and a stale clear from block_a does not wipe block_b.
    let _ = app.update(Message::ChatSelectionChanged {
        block: block_b.clone(),
        text: Some("Second".into()),
    });
    let _ = app.update(Message::ChatSelectionChanged {
        block: block_a.clone(),
        text: None,
    });
    assert_eq!(
        app.connected.as_ref().unwrap().chat.selection,
        Some(ChatSelection {
            block: block_b.clone(),
            text: "Second".into(),
        })
    );

    // Esc clears active selection.
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: Key::Named(keyboard::key::Named::Escape),
        modified_key: Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    assert!(app.connected.as_ref().unwrap().chat.selection.is_none());

    // Editing or deleting the selected message clears its selection.
    let _ = app.update(Message::ChatSelectionChanged {
        block: block_b.clone(),
        text: Some("Second".into()),
    });
    let _ = app.update(core_update(ClientUpdate::ChatEvent(ChatEvent {
        event: Some(chat_event::Event::MessageEdited(ChatMessage {
            id: "m2".into(),
            channel_id: "general".into(),
            author_id: "bob".into(),
            author_name: "Bob".into(),
            content: "Edited message".into(),
            ..ChatMessage::default()
        })),
    })));
    assert!(app.connected.as_ref().unwrap().chat.selection.is_none());

    let _ = app.update(Message::ChatSelectionChanged {
        block: block_b,
        text: Some("Edited".into()),
    });
    let _ = app.update(core_update(ClientUpdate::ChatEvent(ChatEvent {
        event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
            message_id: "m2".into(),
            channel_id: "general".into(),
        })),
    })));
    assert!(app.connected.as_ref().unwrap().chat.selection.is_none());
}
