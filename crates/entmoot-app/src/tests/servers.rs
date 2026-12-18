//! Server switching, reconnects, channel drag, settings, updates, avatars, toasts, and shutdown
//! tests.

use entmoot_client_core::{ClientCommand, ClientUpdate, Departure, SavedServer, UpdateStatus};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{
    ChannelInfo, ChannelKind, Role, UserInfo, VideoStreamKind, VoiceParticipant,
};
use iced::keyboard::{self, Key, Location};
use tokio::sync::mpsc;

use super::{
    blob, connected_app, connected_to, core_update, joined_lounge, loads, sent_commands, watching,
};
use crate::attachments;
use crate::channel_drag::DropEdge;
use crate::state::ServerStatus;
use crate::{
    ActiveStage, EntmootApp, Message, ServerSettingsPage, SettingsPage, TOAST_FADE, TOAST_SHOWN,
};

#[test]
fn a_put_off_update_banner_returns_only_with_news() {
    let (mut app, _) = EntmootApp::boot();
    let update = |version: &str| entmoot_client_core::AvailableUpdate {
        version: version.into(),
        page_url: format!("https://github.com/prokie/entmoot/releases/tag/v{version}"),
        installable: true,
    };
    let status = |status| core_update(ClientUpdate::UpdateStatus(status));
    let shown = |app: &EntmootApp| app.view_update_banner().is_some();

    let _ = app.update(status(UpdateStatus::Available(update("0.2.0"))));
    assert!(shown(&app));
    let _ = app.update(Message::DismissUpdateBanner);
    assert!(!shown(&app));

    // The next background check finds the same release.
    let _ = app.update(status(UpdateStatus::Available(update("0.2.0"))));
    assert!(!shown(&app));

    let _ = app.update(status(UpdateStatus::Available(update("0.3.0"))));
    assert!(shown(&app), "a newer release");

    let _ = app.update(Message::InstallUpdate);
    let _ = app.update(status(UpdateStatus::Ready(update("0.3.0"))));
    let _ = app.update(Message::DismissUpdateBanner);
    assert!(!shown(&app));
    assert!(matches!(app.update_status, UpdateStatus::Ready(_)));
}

#[test]
fn settings_pages_switch_and_close_with_escape() {
    let mut app = connected_app();
    let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
    assert_eq!(app.settings_page, Some(SettingsPage::Audio));
    for page in SettingsPage::ALL {
        let _ = app.update(Message::ShowSettingsPage(page));
        assert_eq!(app.settings_page, Some(page));
        let _ = app.view(app.main_window);
    }

    // A dock button opens its page from another one, and closes the settings from its own.
    let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
    assert_eq!(app.settings_page, Some(SettingsPage::Audio));
    let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
    assert_eq!(app.settings_page, None);

    let _ = app.update(Message::ShowSettingsPage(SettingsPage::Video));
    let escape = Key::Named(keyboard::key::Named::Escape);
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: escape.clone(),
        modified_key: escape,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    assert_eq!(app.settings_page, None);
}

/// The page of the viewed server's settings, while they are open.
fn server_settings_page(app: &EntmootApp) -> Option<ServerSettingsPage> {
    app.connected
        .as_ref()
        .and_then(|conn| conn.server_settings.as_ref())
        .map(|settings| settings.page)
}

pub(super) fn escape_pressed() -> Message {
    let escape = Key::Named(keyboard::key::Named::Escape);
    Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: escape.clone(),
        modified_key: escape,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    })
}

#[test]
fn server_settings_open_from_the_menu_and_close_back_to_the_channel() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));
    app.connected.as_mut().unwrap().self_user.role = Role::Owner as i32;
    assert_eq!(app.visible_text_channel_id().as_deref(), Some("general"));

    let _ = app.update(Message::ShowServerMenu(true));
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    assert!(!app.connected.as_ref().unwrap().server_menu_open);
    assert_eq!(
        server_settings_page(&app),
        Some(ServerSettingsPage::Overview)
    );
    assert_eq!(
        app.visible_text_channel_id(),
        None,
        "the page covers the channel"
    );
    for page in ServerSettingsPage::ALL {
        let _ = app.update(Message::ShowServerSettings(page));
        assert_eq!(server_settings_page(&app), Some(page));
        let _ = app.view(app.main_window);
    }

    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(Message::CopyServerAddress);
    assert_eq!(
        app.status_toast.as_ref().map(|t| t.text.as_str()),
        Some("Address copied to clipboard")
    );

    let _ = app.update(Message::CloseServerSettings);
    assert_eq!(server_settings_page(&app), None);
    assert_eq!(app.visible_text_channel_id().as_deref(), Some("general"));

    // Esc closes them too, after a dialog over them.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    let _ = app.update(Message::ShowProfile(Some("me".into())));
    let _ = app.update(escape_pressed());
    assert_eq!(
        server_settings_page(&app),
        Some(ServerSettingsPage::Members)
    );
    let _ = app.update(escape_pressed());
    assert_eq!(server_settings_page(&app), None);
    assert_eq!(app.visible_text_channel_id().as_deref(), Some("general"));
}

#[test]
fn server_settings_and_settings_take_each_others_place() {
    let mut app = connected_app();
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    let _ = app.update(Message::ToggleSettings(SettingsPage::Profile));
    assert_eq!(app.settings_page, Some(SettingsPage::Profile));
    assert_eq!(server_settings_page(&app), None);
    let _ = app.view(app.main_window);

    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    assert_eq!(app.settings_page, None);
    assert_eq!(
        server_settings_page(&app),
        Some(ServerSettingsPage::Overview)
    );
    let _ = app.view(app.main_window);

    // The audio button opens its page in their place too, and so does the join panel.
    let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
    assert_eq!(server_settings_page(&app), None);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(Message::ShowJoinView);
    assert_eq!(server_settings_page(&app), None);
    assert!(app.show_join_panel);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    assert!(!app.show_join_panel);
}

#[test]
fn switching_servers_or_disconnecting_leaves_server_settings() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(joined_lounge());

    // Picking another server in the rail closes them at once, before it connects.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    let _ = app.update(Message::ConnectSavedServer(1));
    assert_eq!(server_settings_page(&app), None);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    let _ = app.update(connected_to("10.0.0.2"));
    assert_eq!(server_settings_page(&app), None);
    assert!(
        app.background
            .as_ref()
            .is_some_and(|call| call.server_settings.is_none()),
        "the call's server keeps none in the background"
    );

    // Going back to the call's server shows its channel, not its old settings.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(connected_to("10.0.0.1"));
    assert_eq!(app.connected.as_ref().unwrap().host, "10.0.0.1");
    assert_eq!(server_settings_page(&app), None);
    sent_commands(&mut rx);

    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(Message::DisconnectPressed);
    assert_eq!(server_settings_page(&app), None);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::Disconnect]
    ));
}

#[test]
fn a_lost_connection_closes_server_settings_until_it_is_back() {
    let mut app = connected_app();
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "127.0.0.1".into(),
        port: 4433,
    }));
    assert_eq!(server_settings_page(&app), None);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    assert_eq!(
        server_settings_page(&app),
        None,
        "the menu offers none meanwhile"
    );
    let _ = app.view(app.main_window);
}

#[test]
fn a_voice_call_continues_while_another_server_is_viewed() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(joined_lounge());
    let _ = app.update(watching(7));
    let _ = app.update(Message::OpenPopoutWindow);
    sent_commands(&mut rx);

    let _ = app.update(connected_to("10.0.0.2"));
    let viewed = app.connected.as_ref().unwrap();
    assert_eq!(viewed.host, "10.0.0.2");
    assert_eq!(viewed.active_voice_channel, None);
    let call = app.background.as_ref().unwrap();
    assert_eq!(call.active_voice_channel.as_deref(), Some("lounge"));
    assert!(app.popout_window.is_some(), "the call's streams play on");
    assert_eq!(
        app.active_video_tracks(),
        [(7, VideoStreamKind::VideoStreamScreen)]
    );
    let _ = app.view(app.main_window);

    // Updates about the call go to its server.
    let _ = app.update(core_update(ClientUpdate::VoiceParticipantsUpdated(vec![
        VoiceParticipant {
            user_id: "friend".into(),
            ..VoiceParticipant::default()
        },
    ])));
    assert_eq!(app.background.as_ref().unwrap().voice_participants.len(), 1);
    assert!(
        app.connected
            .as_ref()
            .unwrap()
            .voice_participants
            .is_empty()
    );
    sent_commands(&mut rx);

    // The voice bar's Stage button goes back to the call's server.
    let _ = app.update(Message::ShowVoiceStage);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host() == "10.0.0.1"),
        "{sent:?}"
    );
    let _ = app.update(connected_to("10.0.0.1"));
    assert!(app.background.is_none());
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(conn.host, "10.0.0.1");
    assert_eq!(conn.active_voice_channel.as_deref(), Some("lounge"));
    assert_eq!(conn.voice_participants.len(), 1);
    assert_eq!(conn.active_stage, ActiveStage::VoiceStage);
    assert_eq!(conn.watched_streams.len(), 1);
    assert_eq!(
        loads(&sent_commands(&mut rx)),
        ["general"],
        "chat missed while away is reloaded"
    );
}

#[test]
fn the_server_menu_closes_on_escape_and_when_an_item_is_chosen() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let menu_open = |app: &EntmootApp| app.connected.as_ref().unwrap().server_menu_open;

    let _ = app.update(Message::ShowServerMenu(true));
    let _ = app.view(app.main_window);
    assert!(menu_open(&app));
    let escape = Key::Named(keyboard::key::Named::Escape);
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: escape.clone(),
        modified_key: escape,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    assert!(!menu_open(&app));

    let _ = app.update(Message::ShowServerMenu(true));
    let _ = app.update(Message::CreateInvitePressed);
    assert!(!menu_open(&app));
    // The menu's invite lasts a day, as long as a Member's may.
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CreateInvite {
            expires_in_secs: 86_400,
            ..
        }]
    ));

    // Leave Server swaps the menu for its confirmation dialog.
    let _ = app.update(Message::ShowServerMenu(true));
    let _ = app.update(Message::ShowLeaveServer(true));
    assert!(!menu_open(&app));
    assert!(app.connected.as_ref().unwrap().confirm_leave);
}

#[test]
fn dropping_a_dragged_channel_moves_it() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let text = |id: &str| ChannelInfo {
        id: id.into(),
        name: id.into(),
        kind: ChannelKind::ChannelText as i32,
        ..ChannelInfo::default()
    };
    let voice = ChannelInfo {
        kind: ChannelKind::ChannelVoice as i32,
        ..text("lounge")
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![
        text("a"),
        text("b"),
        text("c"),
        voice,
    ])));
    let drag = |app: &mut EntmootApp, over: &str, edge| {
        let _ = app.update(Message::ChannelDragStarted("a".into()));
        let _ = app.update(Message::ChannelDragOver(over.into(), edge));
        let _ = app.view(app.main_window);
    };

    sent_commands(&mut rx);

    // Members cannot drag.
    drag(&mut app, "c", DropEdge::Below);
    assert!(app.connected.as_ref().unwrap().channel_drag.is_none());
    let _ = app.update(Message::ChannelDropped);
    assert!(sent_commands(&mut rx).is_empty());

    app.connected.as_mut().unwrap().self_user.role = Role::Admin as i32;
    drag(&mut app, "c", DropEdge::Below);
    let _ = app.update(Message::ChannelDropped);
    assert!(app.connected.as_ref().unwrap().channel_drag.is_none());
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::UpdateChannel { channel_id, changes }]
                if channel_id == "a" && changes.position == Some(2)
                    && changes.name.is_none()
        ),
        "{sent:?}"
    );

    // Dropping where it already is, or on a channel of the other kind, sends nothing.
    for over in ["b", "lounge"] {
        drag(&mut app, over, DropEdge::Above);
        let _ = app.update(Message::ChannelDropped);
        assert!(sent_commands(&mut rx).is_empty());
    }

    // Esc cancels the drag.
    drag(&mut app, "c", DropEdge::Below);
    let escape = Key::Named(keyboard::key::Named::Escape);
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: escape.clone(),
        modified_key: escape,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    let _ = app.update(Message::ChannelDropped);
    assert!(sent_commands(&mut rx).is_empty());

    // So does the dragged channel's deletion.
    drag(&mut app, "c", DropEdge::Below);
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![
        text("b"),
        text("c"),
    ])));
    assert!(app.connected.as_ref().unwrap().channel_drag.is_none());
}

#[test]
fn invite_card_closes_on_copy_or_dismiss() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));
    let uri = InviteUri::try_new(
        "10.0.0.1",
        4433,
        Some(CertFingerprint::from_bytes([7u8; 32])),
        Some("inv_abc".into()),
    )
    .unwrap();
    let latest = |app: &EntmootApp| app.connected.as_ref().unwrap().latest_invite.clone();

    let _ = app.update(core_update(ClientUpdate::InviteCreated {
        uri: uri.clone(),
    }));
    let shown = latest(&app).expect("the invite card shows");
    let _ = app.view(app.main_window);
    let _ = app.update(Message::CopyInvitePressed(shown));
    assert_eq!(latest(&app), None);

    let _ = app.update(core_update(ClientUpdate::InviteCreated { uri }));
    assert!(latest(&app).is_some());
    let _ = app.update(Message::DismissInvite);
    assert_eq!(latest(&app), None);
}

#[test]
fn leaving_a_server_asks_first_and_forgets_it() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let member = |id: &str, role: Role| UserInfo {
        id: id.into(),
        role: role as i32,
        ..UserInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![
        member("bob", Role::Member),
        member("carol", Role::Owner),
    ])));
    let _ = app.update(core_update(ClientUpdate::MemberLeft {
        user_id: "bob".into(),
    }));
    let users = &app.connected.as_ref().unwrap().users;
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].id, "carol");
    sent_commands(&mut rx);

    // Esc closes the dialog without leaving.
    let _ = app.update(Message::ShowLeaveServer(true));
    let _ = app.view(app.main_window);
    let escape = Key::Named(keyboard::key::Named::Escape);
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: escape.clone(),
        modified_key: escape,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    assert!(!app.connected.as_ref().unwrap().confirm_leave);

    // The only owner cannot leave; with another owner, we can.
    let conn = app.connected.as_mut().unwrap();
    conn.self_user.role = Role::Owner as i32;
    conn.users.clear();
    assert!(conn.is_last_owner());
    let _ = app.update(Message::ShowLeaveServer(true));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ConfirmLeaveServer);
    assert!(sent_commands(&mut rx).is_empty());
    let conn = app.connected.as_mut().unwrap();
    conn.users.push(member("carol", Role::Owner));
    assert!(!conn.is_last_owner());
    let _ = app.update(Message::ShowLeaveServer(true));
    let _ = app.update(Message::ConfirmLeaveServer);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::LeaveServer]),
        "{sent:?}"
    );
    assert!(!app.connected.as_ref().unwrap().confirm_leave);

    let _ = app.update(core_update(ClientUpdate::Disconnected));
    let _ = app.update(core_update(ClientUpdate::LeftServer {
        server_name: "Server 10.0.0.1".into(),
        saved_servers: app.saved_servers[1..].to_vec(),
        departure: Departure::Left,
    }));
    assert!(app.connected.is_none());
    assert!(app.show_join_panel);
    let hosts: Vec<&str> = app.saved_servers.iter().map(|s| s.host.as_str()).collect();
    assert_eq!(hosts, ["10.0.0.2"]);
    assert_eq!(
        app.status_toast.as_ref().map(|toast| toast.text.as_str()),
        Some("You left Server 10.0.0.1.")
    );
}

#[test]
fn a_dropped_server_stays_shown_while_it_reconnects() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(joined_lounge());
    let _ = app.update(Message::SelectTextChannel("general".into()));
    sent_commands(&mut rx);

    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "10.0.0.1".into(),
        port: 4433,
    }));
    let _ = app.update(core_update(ClientUpdate::Reconnecting {
        host: "10.0.0.1".into(),
        port: 4433,
        attempt: 2,
    }));
    let _ = app.view(app.main_window);
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(conn.reconnect_attempt, Some(2));
    assert_eq!(conn.active_voice_channel.as_deref(), Some("lounge"));
    assert!(!app.show_join_panel);

    // Messages wait for the connection; Retry Now asks the core to try at once.
    let _ = app.update(Message::ChatDraftChanged("still there?".into()));
    let _ = app.update(Message::SendChat);
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::RetryReconnect);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host() == "10.0.0.1"),
        "{sent:?}"
    );

    // Back: same channel and stage, its messages reloaded, then the call rejoined.
    let _ = app.update(connected_to("10.0.0.1"));
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(conn.reconnect_attempt, None);
    assert_eq!(conn.selected_text_channel.as_deref(), Some("general"));
    assert_eq!(conn.chat.draft("general"), "still there?");
    assert_eq!(loads(&sent_commands(&mut rx)), ["general"]);
    let _ = app.update(joined_lounge());
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(conn.active_stage, ActiveStage::TextChat);
    assert_eq!(conn.active_voice_channel.as_deref(), Some("lounge"));
}

#[test]
fn a_saved_server_is_removed_without_connecting() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    sent_commands(&mut rx);

    // The connected server is left with Leave Server instead.
    let _ = app.update(Message::ShowRemoveSavedServer(0));
    assert!(app.confirm_remove_saved.is_none());

    // Cancel keeps it; confirming removes it.
    let _ = app.update(Message::ShowRemoveSavedServer(1));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::CancelRemoveSavedServer);
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::ShowRemoveSavedServer(1));
    let _ = app.update(Message::ConfirmRemoveSavedServer);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::RemoveSavedServer { host, port: 4433 }] if host == "10.0.0.2"
        ),
        "{sent:?}"
    );
    assert!(app.confirm_remove_saved.is_none());

    let _ = app.update(core_update(ClientUpdate::SavedServerRemoved {
        server_name: "10.0.0.2".into(),
        saved_servers: app.saved_servers[..1].to_vec(),
    }));
    let hosts: Vec<&str> = app.saved_servers.iter().map(|s| s.host.as_str()).collect();
    assert_eq!(hosts, ["10.0.0.1"]);
    assert!(
        app.connected.is_some(),
        "still connected to the other server"
    );
}

#[test]
fn a_saved_server_cannot_be_removed_after_connecting_to_it() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    sent_commands(&mut rx);

    let _ = app.update(Message::ShowRemoveSavedServer(1));
    assert!(app.confirm_remove_saved.is_some());

    let _ = app.update(connected_to("10.0.0.2"));
    sent_commands(&mut rx);
    let _ = app.update(Message::ConfirmRemoveSavedServer);
    assert!(sent_commands(&mut rx).is_empty());
    assert!(app.confirm_remove_saved.is_none());
}

#[test]
fn the_background_server_is_dropped_when_its_call_ends() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(joined_lounge());
    let _ = app.update(watching(7));
    let _ = app.update(connected_to("10.0.0.2"));

    // Losing the viewed server leaves the call alone.
    let _ = app.update(core_update(ClientUpdate::Disconnected));
    assert!(app.connected.is_none());
    assert!(app.background.is_some());
    assert_eq!(app.active_video_tracks().len(), 1);

    let _ = app.update(connected_to("10.0.0.2"));
    let _ = app.update(core_update(ClientUpdate::VoiceLeft));
    assert!(app.background.is_none());
    assert_eq!(app.connected.as_ref().unwrap().host, "10.0.0.2");
    assert!(app.active_video_tracks().is_empty());
    sent_commands(&mut rx);

    // Clicking the viewed server does not reconnect to it.
    let _ = app.update(Message::ShowJoinView);
    let _ = app.update(Message::ConnectSavedServer(1));
    assert!(!app.show_join_panel);
    assert!(sent_commands(&mut rx).is_empty());
}

#[test]
fn status_toasts_fade_out() {
    let mut app = connected_app();
    let _ = app.update(Message::CopyInvitePressed("entmoot://invite".into()));
    let shown_at = app.status_toast.as_ref().unwrap().shown_at;
    assert_eq!(app.status_toast.as_ref().unwrap().opacity(shown_at), 1.0);

    let _ = app.update(Message::ToastTick(shown_at + TOAST_SHOWN));
    let half_faded = app
        .status_toast
        .as_ref()
        .unwrap()
        .opacity(shown_at + TOAST_SHOWN + TOAST_FADE / 2);
    assert!((half_faded - 0.5).abs() < 0.01, "{half_faded}");

    let _ = app.update(Message::ToastTick(shown_at + TOAST_SHOWN + TOAST_FADE));
    assert!(app.status_toast.is_none());
}

#[test]
fn member_avatars_load_and_stay_until_removed() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let bob = |avatar: Option<BlobHash>| UserInfo {
        id: "bob".into(),
        display_name: "Bob".into(),
        online: true,
        avatar_hash: avatar.map(|hash| hash.to_string()),
        ..UserInfo::default()
    };
    let load_requests = |rx: &mut mpsc::UnboundedReceiver<ClientCommand>| -> Vec<BlobHash> {
        sent_commands(rx)
            .into_iter()
            .filter_map(|cmd| match cmd {
                ClientCommand::LoadImage { hash } => Some(hash),
                _ => None,
            })
            .collect()
    };

    let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![bob(Some(
        blob(7),
    ))])));
    assert_eq!(load_requests(&mut rx), vec![blob(7)]);
    let _ = app.update(core_update(ClientUpdate::ImageLoaded {
        hash: blob(7),
        result: Ok(entmoot_client_core::DecodedImage {
            width: 1,
            height: 1,
            frames: vec![entmoot_client_core::ImageFrame {
                rgba: vec![0u8; 4].into(),
                delay: std::time::Duration::ZERO,
            }],
        }),
    }));
    let images = |app: &EntmootApp| -> bool {
        matches!(
            app.connected.as_ref().unwrap().images.get(&blob(7)),
            Some(attachments::ImageSlot::Ready(_))
        )
    };
    assert!(images(&app));
    let _ = app.view(app.main_window);

    // Other changes to Bob keep his avatar; a new one replaces it.
    let _ = app.update(core_update(ClientUpdate::UserUpdated(UserInfo {
        online: false,
        ..bob(Some(blob(7)))
    })));
    assert!(images(&app));
    assert!(load_requests(&mut rx).is_empty());
    let _ = app.update(core_update(ClientUpdate::UserUpdated(bob(Some(blob(8))))));
    assert_eq!(load_requests(&mut rx), vec![blob(8)]);
    assert!(
        app.connected
            .as_ref()
            .unwrap()
            .images
            .get(&blob(7))
            .is_none()
    );

    let _ = app.update(core_update(ClientUpdate::MemberLeft {
        user_id: "bob".into(),
    }));
    assert!(
        app.connected
            .as_ref()
            .unwrap()
            .images
            .get(&blob(8))
            .is_none()
    );

    // Our own avatar is shown from the profile, connected or not.
    let _ = app.update(core_update(ClientUpdate::AvatarChanged(Some(
        entmoot_client_core::DecodedImage {
            width: 1,
            height: 1,
            frames: vec![entmoot_client_core::ImageFrame {
                rgba: vec![0u8; 4].into(),
                delay: std::time::Duration::ZERO,
            }],
        },
    ))));
    assert!(app.own_avatar.is_some());
    let _ = app.view(app.main_window);
    let _ = app.update(Message::RemoveAvatar);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetAvatar { path: None }]
    ));
    let _ = app.update(core_update(ClientUpdate::AvatarChanged(None)));
    assert!(app.own_avatar.is_none());
}

#[test]
fn settings_rename_us_once_the_typed_name_is_valid_and_new() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(core_update(ClientUpdate::DisplayNameChanged(
        "Alice".into(),
    )));
    app.settings_page = Some(SettingsPage::Profile);

    // The saved name, a blank one and one too long are not sent.
    for typed in [" Alice ", "  ", &"a".repeat(33)] {
        let _ = app.update(Message::DisplayNameChanged(typed.to_string()));
        let _ = app.update(Message::SaveDisplayName);
    }
    assert!(sent_commands(&mut rx).is_empty());

    let _ = app.update(Message::DisplayNameChanged(" Alicia ".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SaveDisplayName);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetDisplayName(name)] if name == "Alicia"
    ));
    let _ = app.update(core_update(ClientUpdate::DisplayNameChanged(
        "Alicia".into(),
    )));
    assert_eq!(
        (app.display_name.as_str(), app.display_name_input.as_str()),
        ("Alicia", "Alicia")
    );
}

#[test]
fn server_avatar_loads_caches_and_clears_on_removal() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);

    let hash = BlobHash::from_bytes([42u8; 32]);
    let key = ("127.0.0.1".to_string(), 4433u16);

    // Server avatar update asks core to load the image blob.
    let _ = app.update(core_update(ClientUpdate::ServerAvatarUpdated {
        host: key.0.clone(),
        port: key.1,
        avatar_hash: Some(hash.to_string()),
        saved_servers: vec![SavedServer {
            name: "Test".into(),
            host: key.0.clone(),
            port: key.1,
            fingerprint: None,
            avatar_hash: Some(hash.to_string()),
        }],
    }));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::LoadImage { hash: h }] if *h == hash
    ));

    // Once decoded, it is cached for the server rail and server menu.
    let _ = app.update(core_update(ClientUpdate::ImageLoaded {
        hash,
        result: Ok(entmoot_client_core::DecodedImage {
            width: 1,
            height: 1,
            frames: vec![entmoot_client_core::ImageFrame {
                rgba: vec![255u8; 4].into(),
                delay: std::time::Duration::ZERO,
            }],
        }),
    }));
    assert!(app.server_avatars.contains_key(&key));
    let _ = app.view(app.main_window);

    // Removing the server avatar sends SetServerAvatar(None) and clears the cached handle.
    let _ = app.update(Message::RemoveServerAvatar);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetServerAvatar { path: None }]
    ));
    let _ = app.update(core_update(ClientUpdate::ServerAvatarUpdated {
        host: key.0.clone(),
        port: key.1,
        avatar_hash: None,
        saved_servers: vec![SavedServer {
            name: "Test".into(),
            host: key.0.clone(),
            port: key.1,
            fingerprint: None,
            avatar_hash: None,
        }],
    }));
    assert!(!app.server_avatars.contains_key(&key));
}

#[test]
fn closing_main_window_drops_actor_channel_for_clean_disconnect() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _ = app.update(Message::ActorReady(tx));
    let _ = app.update(watching(7));
    let _ = app.update(Message::OpenPopoutWindow);
    assert!(app.popout_window.is_some());
    assert!(!app.shutting_down);

    let _ = app.update(Message::WindowClosed(app.main_window));
    assert!(app.shutting_down);
    assert!(app.cmd_tx.is_none());
    assert!(app.popout_window.is_none());
    assert!(
        matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)),
        "actor command channel must close immediately so QUIC CONNECTION_CLOSE is sent"
    );
}

/// `ClientUpdate::ConnectFailed` for the server at `host` (port 4433).
fn connect_failed(host: &str, reason: &str) -> Message {
    core_update(ClientUpdate::ConnectFailed {
        host: host.into(),
        port: 4433,
        reason: reason.into(),
    })
}

fn status_of<'a>(app: &'a EntmootApp, host: &str) -> ServerStatus<'a> {
    app.server_status(host, 4433)
}

fn shown_offline(app: &EntmootApp) -> Option<&str> {
    app.shown_offline_server().map(|(_, srv)| srv.host.as_str())
}

#[test]
fn clicking_an_offline_server_connects_and_shows_its_status_card() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    assert_eq!(status_of(&app, "10.0.0.1"), ServerStatus::Connected);
    assert_eq!(status_of(&app, "10.0.0.2"), ServerStatus::NotConnected);
    sent_commands(&mut rx);

    // A click connects at once and shows its card; another one does not queue a second try.
    let _ = app.update(Message::ConnectSavedServer(1));
    let _ = app.update(Message::ConnectSavedServer(1));
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host() == "10.0.0.2"),
        "{sent:?}"
    );
    assert_eq!(shown_offline(&app), Some("10.0.0.2"));
    assert_eq!(status_of(&app, "10.0.0.2"), ServerStatus::Connecting);
    let _ = app.view(app.main_window);

    // It may not be removed while we connect.
    let _ = app.update(Message::ShowRemoveSavedServer(1));
    assert!(app.confirm_remove_saved.is_none());

    // A failure stays on its card, without a banner.
    let _ = app.update(core_update(ClientUpdate::Connecting {
        host: "10.0.0.2".into(),
        port: 4433,
    }));
    let _ = app.update(connect_failed("10.0.0.2", "Timed out"));
    assert_eq!(
        status_of(&app, "10.0.0.2"),
        ServerStatus::Failed("Timed out")
    );
    assert_eq!(shown_offline(&app), Some("10.0.0.2"));
    assert_eq!(app.error_banner, None);
    let _ = app.view(app.main_window);

    // Retry tries again.
    let _ = app.update(Message::ConnectSavedServer(1));
    assert_eq!(status_of(&app, "10.0.0.2"), ServerStatus::Connecting);
    assert_eq!(sent_commands(&mut rx).len(), 1);
    let _ = app.update(connect_failed("10.0.0.2", "Timed out"));

    // Remove Server takes the card away.
    let _ = app.update(Message::ShowRemoveSavedServer(1));
    let _ = app.update(Message::ConfirmRemoveSavedServer);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::RemoveSavedServer { host, .. }] if host == "10.0.0.2"),
        "{sent:?}"
    );
    let _ = app.update(core_update(ClientUpdate::SavedServerRemoved {
        server_name: "10.0.0.2".into(),
        saved_servers: app.saved_servers[..1].to_vec(),
    }));
    assert_eq!(shown_offline(&app), None);
    assert!(app.connect_failures.is_empty());
    assert!(app.show_join_panel);
    let _ = app.view(app.main_window);
}

#[test]
fn a_connected_server_picked_from_a_status_card_is_shown() {
    let mut app = EntmootApp::boot().0;
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(Message::ConnectSavedServer(1));
    assert_eq!(shown_offline(&app), Some("10.0.0.2"));

    let _ = app.update(Message::ConnectSavedServer(0));
    assert_eq!(shown_offline(&app), None);
    assert!(!app.show_join_panel);
    assert_eq!(app.visible_text_channel_id().as_deref(), Some("general"));

    // So is the join panel, and a channel picked in the sidebar.
    let _ = app.update(Message::ConnectSavedServer(1));
    let _ = app.update(Message::ShowJoinView);
    assert_eq!(shown_offline(&app), None);
    assert!(app.show_join_panel);
    let _ = app.update(Message::ConnectSavedServer(1));
    let _ = app.update(Message::SelectTextChannel("general".into()));
    assert_eq!(shown_offline(&app), None);
    assert!(!app.show_join_panel);
}

#[test]
fn a_server_coming_back_by_itself_leaves_a_status_card_alone() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "10.0.0.1".into(),
        port: 4433,
    }));
    assert_eq!(status_of(&app, "10.0.0.1"), ServerStatus::Reconnecting);

    let _ = app.update(Message::ConnectSavedServer(1));
    let _ = app.update(connected_to("10.0.0.1"));
    assert_eq!(status_of(&app, "10.0.0.1"), ServerStatus::Connected);
    assert_eq!(shown_offline(&app), Some("10.0.0.2"));

    // The server we picked is shown once it connects.
    let _ = app.update(connected_to("10.0.0.2"));
    assert_eq!(shown_offline(&app), None);
    assert!(!app.show_join_panel);
    assert_eq!(app.connected.as_ref().unwrap().host, "10.0.0.2");
    assert_eq!(status_of(&app, "10.0.0.2"), ServerStatus::Connected);
    assert_eq!(status_of(&app, "10.0.0.1"), ServerStatus::NotConnected);
}

#[test]
fn a_dropped_server_is_marked_lost_but_one_we_left_is_not() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "10.0.0.1".into(),
        port: 4433,
    }));
    // Showing another server stops reconnecting to it.
    let _ = app.update(Message::ConnectSavedServer(1));
    let _ = app.update(connected_to("10.0.0.2"));
    assert_eq!(
        status_of(&app, "10.0.0.1"),
        ServerStatus::Failed("Connection lost")
    );

    // Disconnecting on purpose leaves it not connected, rather than failed.
    let _ = app.update(Message::DisconnectPressed);
    let _ = app.update(core_update(ClientUpdate::Disconnected));
    assert_eq!(status_of(&app, "10.0.0.2"), ServerStatus::NotConnected);
    assert_eq!(shown_offline(&app), None);
}

#[test]
fn the_viewed_server_giving_up_on_reconnecting_shows_its_status_card() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "10.0.0.1".into(),
        port: 4433,
    }));
    let _ = app.update(connect_failed("10.0.0.1", "Certificate rejected"));
    let _ = app.update(core_update(ClientUpdate::Disconnected));
    assert!(app.connected.is_none());
    assert_eq!(shown_offline(&app), Some("10.0.0.1"));
    assert_eq!(
        status_of(&app, "10.0.0.1"),
        ServerStatus::Failed("Certificate rejected")
    );
    assert_eq!(app.error_banner, None);
    let _ = app.view(app.main_window);
}

#[test]
fn a_failure_no_status_card_shows_gets_a_banner() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));

    // A server we were not looking at, since we went back to the one we are on.
    let _ = app.update(Message::ConnectSavedServer(1));
    let _ = app.update(Message::ConnectSavedServer(0));
    let _ = app.update(connect_failed("10.0.0.2", "Timed out"));
    assert_eq!(
        app.error_banner.as_deref(),
        Some("Couldn't connect to 10.0.0.2: Timed out")
    );
    assert_eq!(
        status_of(&app, "10.0.0.2"),
        ServerStatus::Failed("Timed out")
    );

    // An invite to a server not saved yet.
    let _ = app.update(Message::ShowJoinView);
    let _ = app.update(core_update(ClientUpdate::Connecting {
        host: "10.0.0.9".into(),
        port: 4433,
    }));
    let _ = app.update(connect_failed("10.0.0.9", "Invite code has expired"));
    assert_eq!(
        app.error_banner.as_deref(),
        Some("Couldn't connect to 10.0.0.9:4433: Invite code has expired")
    );
    assert!(
        !app.connect_failures
            .contains_key(&("10.0.0.9".into(), 4433))
    );
    assert!(app.connecting.is_empty());
}

#[test]
fn clicking_a_reconnecting_server_retries_at_once() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "10.0.0.1".into(),
        port: 4433,
    }));
    let _ = app.update(Message::ShowJoinView);
    sent_commands(&mut rx);

    let _ = app.update(Message::ConnectSavedServer(0));
    assert!(!app.show_join_panel);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host() == "10.0.0.1"),
        "{sent:?}"
    );
    assert_eq!(status_of(&app, "10.0.0.1"), ServerStatus::Reconnecting);
}

#[test]
fn cancelling_a_connect_leaves_the_server_not_connected() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(Message::ConnectSavedServer(1));
    sent_commands(&mut rx);

    let cancel = || Message::CancelConnect {
        host: "10.0.0.2".into(),
        port: 4433,
    };
    let _ = app.update(cancel());
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(sent.as_slice(), [ClientCommand::CancelConnect { host, port: 4433 }] if host == "10.0.0.2"),
        "{sent:?}"
    );
    let _ = app.update(core_update(ClientUpdate::ConnectCancelled {
        host: "10.0.0.2".into(),
        port: 4433,
    }));
    assert_eq!(status_of(&app, "10.0.0.2"), ServerStatus::NotConnected);
    assert_eq!(shown_offline(&app), Some("10.0.0.2"));
    assert_eq!(app.error_banner, None);
    let _ = app.view(app.main_window);

    // Nothing to cancel once it stopped.
    let _ = app.update(cancel());
    assert!(sent_commands(&mut rx).is_empty());
}
