//! Unit and UI-integration tests for [`crate::EntmootApp`].

use std::path::PathBuf;
use std::time::{Duration, Instant};

use entmoot_client_core::{
    ClientCommand, ClientUpdate, Departure, ListedInvite, SavedServer, UpdateStatus, VideoFrameSlot,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::{CertFingerprint, InviteUri};
use entmoot_proto::wire::{
    AttachmentInfo, BanInfo, ChannelInfo, ChannelKind, InviteInfo, Role, UserInfo, VideoStreamInfo,
    VideoStreamKind, VoiceParticipant,
};
use iced::keyboard::{self, Key, Location};
use iced::window;
use tokio::sync::mpsc;

use crate::attachments::{self, SaveState};
use crate::channel_drag::DropEdge;
use crate::video_stage::{VideoLayout, VideoStageState};
use crate::{
    ActiveStage, AdminTab, ConnectedServerState, EntmootApp, FullscreenState, LocalVideoState,
    MentionKey, MenuPlace, Message, ParticipantMenu, SettingsPage, TOAST_FADE, TOAST_SHOWN,
};

pub(crate) fn connected_app() -> EntmootApp {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(core_update(ClientUpdate::Connected {
        server_name: "Test".into(),
        server_avatar_hash: None,
        host: "127.0.0.1".into(),
        port: 4433,
        server_fingerprint: CertFingerprint::from_bytes([0; 32]),
        self_user: UserInfo::default(),
        channels: Vec::new(),
        users: Vec::new(),
        read_states: Vec::new(),
        voice_channels: Vec::new(),
        saved_servers: Vec::new(),
    }));
    app
}

fn core_update(update: ClientUpdate) -> Message {
    Message::CoreUpdate(Box::new(update))
}

pub(crate) fn watching(track_id: u32) -> Message {
    core_update(ClientUpdate::VideoStreamWatching {
        track_id,
        frame_slot: VideoFrameSlot::default(),
    })
}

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
fn viewers_of_our_streams_are_named_until_they_stop() {
    let mut app = connected_app();
    let live = |track_id| LocalVideoState::Live {
        info: VideoStreamInfo {
            video_track_id: track_id,
            ..VideoStreamInfo::default()
        },
        backend_label: String::new(),
        preview: VideoFrameSlot::default(),
        hidden: false,
    };
    let viewers = |track_id, ids: &[&str]| {
        core_update(ClientUpdate::StreamViewersUpdated {
            track_id,
            user_ids: ids.iter().map(|id| id.to_string()).collect(),
        })
    };
    {
        let conn = app.connected.as_mut().unwrap();
        conn.screen_share = live(1);
        conn.webcam = live(2);
        conn.voice_participants = ["bob", "alice"]
            .into_iter()
            .map(|name| VoiceParticipant {
                user_id: format!("id-{name}"),
                display_name: name.into(),
                ..VoiceParticipant::default()
            })
            .collect();
    }
    fn conn(app: &EntmootApp) -> &ConnectedServerState {
        app.connected.as_ref().unwrap()
    }
    assert_eq!(
        conn(&app).own_viewer_names(),
        None,
        "the server has not said"
    );

    let _ = app.update(viewers(1, &[]));
    assert_eq!(conn(&app).own_viewer_names(), Some(Vec::new()));
    let _ = app.update(viewers(1, &["id-bob", "id-alice"]));
    let _ = app.update(viewers(2, &["id-bob", "id-carol"]));
    assert_eq!(
        conn(&app).stream_viewer_names(1),
        Some(vec!["alice".to_string(), "bob".to_string()])
    );
    assert_eq!(
        conn(&app).own_viewer_names(),
        Some(vec!["alice".into(), "bob".into(), "id-carol".into()]),
        "each viewer once, by name where known"
    );

    let _ = app.update(core_update(ClientUpdate::ScreenShareStopped));
    assert_eq!(conn(&app).stream_viewer_names(1), None);
    assert_eq!(
        conn(&app).own_viewer_names(),
        Some(vec!["bob".into(), "id-carol".into()])
    );
}

#[test]
fn fullscreen_toggles_and_ends_with_the_stream() {
    let mut app = connected_app();
    let main = app.main_window;
    let _ = app.update(Message::ToggleStreamFullscreen(7));
    assert_eq!(
        app.fullscreen, None,
        "only an active video stream goes fullscreen"
    );

    let _ = app.update(watching(7));
    let _ = app.update(Message::ToggleStreamFullscreen(7));
    assert_eq!(
        app.fullscreen,
        Some(FullscreenState {
            track_id: 7,
            window: main
        })
    );
    assert!(app.view_fullscreen_stream(main).is_some());
    let _ = app.update(Message::ToggleStreamFullscreen(7));
    assert_eq!(app.fullscreen, None, "toggling again leaves fullscreen");

    let _ = app.update(Message::ToggleStreamFullscreen(7));
    let _ = app.update(core_update(ClientUpdate::VideoStreamUnwatched {
        track_id: 7,
    }));
    assert_eq!(app.fullscreen, None, "the stream ending leaves fullscreen");
    assert!(app.view_fullscreen_stream(main).is_none());
}

#[test]
fn voice_bitrate_follows_the_core_and_notes_a_channel_cap() {
    let mut app = connected_app();
    let lounge = ChannelInfo {
        id: "lounge".into(),
        name: "Lounge".into(),
        kind: ChannelKind::ChannelVoice as i32,
        position: 0,
        bitrate_cap_kbps: 96,
        afk_timeout_secs: 0,
    };
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![lounge])));
    app.bitrate_kbps = 192;
    let _ = app.update(core_update(ClientUpdate::VoiceJoined {
        channel_id: "lounge".into(),
        assigned_track_id: 1,
        participants: Vec::new(),
        active_streams: Vec::new(),
        active_speakers: Vec::new(),
        bitrate_kbps: 96,
    }));
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(conn.voice_bitrate_kbps, 96);
    assert!(app.view_bitrate_cap_note().is_some());

    // A preferred bitrate under the cap is sent as is.
    app.bitrate_kbps = 64;
    let _ = app.update(core_update(ClientUpdate::VoiceBitrateChanged(64)));
    assert_eq!(app.connected.as_ref().unwrap().voice_bitrate_kbps, 64);
    assert!(app.view_bitrate_cap_note().is_none());
}

#[test]
fn escape_leaves_fullscreen() {
    let mut app = connected_app();
    let _ = app.update(watching(7));
    let _ = app.update(Message::ToggleStreamFullscreen(7));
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
    assert_eq!(app.fullscreen, None);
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

#[test]
fn popout_opens_docks_and_closes_when_streams_end() {
    let mut app = connected_app();
    // Cannot open popout when no video tiles exist.
    let _ = app.update(Message::OpenPopoutWindow);
    assert_eq!(app.popout_window, None);

    let _ = app.update(watching(7));
    let _ = app.update(watching(8));
    let _ = app.update(Message::OpenPopoutWindow);
    let popout = app.popout_window.expect("popout window should open");
    assert_ne!(popout, app.main_window);

    // Pin always-on-top toggles cleanly.
    let _ = app.update(Message::TogglePopoutOnTop);
    assert!(app.popout_on_top);

    // Docking closes the popout and clears always-on-top.
    let _ = app.update(Message::ClosePopoutWindow);
    assert_eq!(app.popout_window, None);
    assert!(!app.popout_on_top);

    // Re-opening and ending all streams auto-closes the popout.
    let _ = app.update(Message::OpenPopoutWindow);
    assert!(app.popout_window.is_some());
    let _ = app.update(core_update(ClientUpdate::VideoStreamUnwatched {
        track_id: 7,
    }));
    assert!(
        app.popout_window.is_some(),
        "popout stays open while another stream remains"
    );
    let _ = app.update(core_update(ClientUpdate::VideoStreamUnwatched {
        track_id: 8,
    }));
    assert_eq!(
        app.popout_window, None,
        "popout auto-closes when the last stream ends"
    );
}

#[test]
fn popout_fullscreen_targets_popout_window_and_clears_on_close() {
    let mut app = connected_app();
    let _ = app.update(watching(11));
    let _ = app.update(watching(12));
    let _ = app.update(Message::PopOutStream(12));

    let popout = app.popout_window.expect("popout should open");
    assert_eq!(app.video_stage.layout, VideoLayout::Spotlight);
    assert_eq!(app.video_stage.spotlight_track, Some(12));

    let _ = app.update(Message::ToggleStreamFullscreen(12));
    assert_eq!(
        app.fullscreen,
        Some(FullscreenState {
            track_id: 12,
            window: popout
        })
    );
    assert!(app.view_fullscreen_stream(popout).is_some());
    assert!(app.view_fullscreen_stream(app.main_window).is_none());

    // Closing the popout via OS close button clears both popout and its fullscreen state.
    let _ = app.update(Message::WindowClosed(popout));
    assert_eq!(app.popout_window, None);
    assert_eq!(app.fullscreen, None);
}

#[test]
fn leaving_voice_resets_video_stage_and_closes_popout() {
    let mut app = connected_app();
    let _ = app.update(watching(1));
    let _ = app.update(watching(2));
    let _ = app.update(Message::SpotlightStream(2));
    let _ = app.update(Message::ToggleFilmstrip);
    let _ = app.update(Message::OpenPopoutWindow);

    let _ = app.update(core_update(ClientUpdate::VoiceLeft));
    assert_eq!(app.popout_window, None);
    assert_eq!(app.video_stage, VideoStageState::default());
    assert_eq!(app.fullscreen, None);
}

/// Connected to a server at `host` with a text and a voice channel.
fn connected_to(host: &str) -> Message {
    let channel = |id: &str, kind: ChannelKind| ChannelInfo {
        id: id.into(),
        name: id.into(),
        kind: kind as i32,
        ..ChannelInfo::default()
    };
    core_update(ClientUpdate::Connected {
        server_name: format!("Server {host}"),
        server_avatar_hash: None,
        host: host.into(),
        port: 4433,
        server_fingerprint: CertFingerprint::from_bytes([0; 32]),
        self_user: UserInfo::default(),
        channels: vec![
            channel("general", ChannelKind::ChannelText),
            channel("lounge", ChannelKind::ChannelVoice),
        ],
        users: Vec::new(),
        read_states: Vec::new(),
        voice_channels: Vec::new(),
        saved_servers: ["10.0.0.1", "10.0.0.2"]
            .map(|host| SavedServer {
                name: host.into(),
                host: host.into(),
                port: 4433,
                fingerprint: None,
                avatar_hash: None,
            })
            .to_vec(),
    })
}

fn joined_lounge() -> Message {
    core_update(ClientUpdate::VoiceJoined {
        channel_id: "lounge".into(),
        assigned_track_id: 1,
        participants: Vec::new(),
        active_streams: Vec::new(),
        active_speakers: Vec::new(),
        bitrate_kbps: 64,
    })
}

fn loads(sent: &[ClientCommand]) -> Vec<&str> {
    sent.iter()
        .filter_map(|cmd| match cmd {
            ClientCommand::LoadMessages { channel_id, .. } => Some(channel_id.as_str()),
            _ => None,
        })
        .collect()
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
        matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host == "10.0.0.1"),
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
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CreateInvite { .. }]
    ));

    // Leave Server swaps the menu for its confirmation dialog.
    let _ = app.update(Message::ShowServerMenu(true));
    let _ = app.update(Message::ShowLeaveServer(true));
    assert!(!menu_open(&app));
    assert!(app.connected.as_ref().unwrap().confirm_leave);
}

/// A voice channel `lounge` holding us and `others`, with each of them a member of `role`.
fn in_voice_with(app: &mut EntmootApp, self_role: Role, others: &[(&str, Role)]) {
    let conn = app.connected.as_mut().unwrap();
    conn.self_user = UserInfo {
        id: "me".into(),
        display_name: "Me".into(),
        role: self_role as i32,
        online: true,
        ..UserInfo::default()
    };
    conn.users = std::iter::once(conn.self_user.clone())
        .chain(others.iter().map(|(id, role)| UserInfo {
            id: (*id).into(),
            display_name: id.to_uppercase(),
            role: *role as i32,
            online: true,
            public_key: (0..32).collect(),
            ..UserInfo::default()
        }))
        .collect();
    conn.channels = vec![ChannelInfo {
        id: "lounge".into(),
        name: "Lounge".into(),
        kind: ChannelKind::ChannelVoice as i32,
        ..ChannelInfo::default()
    }];
    conn.active_voice_channel = Some("lounge".into());
    conn.voice_participants = conn
        .users
        .iter()
        .zip(1..)
        .map(|(u, track)| VoiceParticipant {
            user_id: u.id.clone(),
            display_name: u.display_name.clone(),
            voice_track_id: track,
            ..VoiceParticipant::default()
        })
        .collect();
}

#[test]
fn only_admins_and_owners_kick_and_never_above_their_rank() {
    let mut app = connected_app();
    let others = [
        ("member", Role::Member),
        ("admin", Role::Admin),
        ("owner", Role::Owner),
    ];
    let can_kick = |app: &EntmootApp| -> Vec<&'static str> {
        let conn = app.connected.as_ref().unwrap();
        ["me", "member", "admin", "owner", "stranger"]
            .into_iter()
            .filter(|id| conn.can_kick_from_voice(id))
            .collect()
    };
    in_voice_with(&mut app, Role::Member, &others);
    assert!(can_kick(&app).is_empty());
    in_voice_with(&mut app, Role::Admin, &others);
    assert_eq!(can_kick(&app), ["member", "admin"]);
    in_voice_with(&mut app, Role::Owner, &others);
    assert_eq!(can_kick(&app), ["member", "admin", "owner"]);
}

#[test]
fn the_participant_menu_opens_profiles_mutes_and_kicks() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    in_voice_with(
        &mut app,
        Role::Admin,
        &[("ann", Role::Member), ("olive", Role::Owner)],
    );
    let conn = |app: &EntmootApp| -> (Option<ParticipantMenu>, Option<String>) {
        let conn = app.connected.as_ref().unwrap();
        (conn.participant_menu.clone(), conn.profile.clone())
    };
    let menu = |user_id: &str, place| ParticipantMenu {
        user_id: user_id.into(),
        place,
    };

    // Right-clicking someone on the stage opens their menu there; the view draws it.
    let _ = app.update(Message::OpenParticipantMenu(menu("ann", MenuPlace::Stage)));
    let _ = app.view(app.main_window);
    assert_eq!(conn(&app).0, Some(menu("ann", MenuPlace::Stage)));
    let conn_state = app.connected.as_ref().unwrap();
    assert_eq!(conn_state.voice_track_of("ann"), Some(2));
    assert_eq!(
        conn_state.voice_track_of("me"),
        None,
        "we cannot mute ourselves"
    );
    assert_eq!(
        conn_state.voice_channel_of("ann").map(|c| c.name.as_str()),
        Some("Lounge")
    );

    // Mute for Me keeps the menu open, as it shows the new state.
    let _ = app.update(Message::ToggleTrackMute(2));
    assert_eq!(app.track_mutes.get(&2), Some(&true));
    assert!(conn(&app).0.is_some());

    // View Profile swaps the menu for the profile card, which Esc closes.
    let _ = app.update(Message::ShowProfile(Some("ann".into())));
    let _ = app.view(app.main_window);
    assert_eq!(conn(&app), (None, Some("ann".into())));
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
    assert_eq!(conn(&app), (None, None));
    sent_commands(&mut rx);

    // Kicking closes the menu; only those of our rank or below are sent to the server.
    let _ = app.update(Message::OpenParticipantMenu(menu(
        "olive",
        MenuPlace::Sidebar,
    )));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::KickFromVoice("olive".into()));
    assert_eq!(conn(&app), (None, None));
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::KickFromVoice("ann".into()));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::KickFromVoice { user_id }] if user_id == "ann"
    ));
}

#[test]
fn being_kicked_or_moved_to_afk_says_so() {
    let mut app = connected_app();
    in_voice_with(&mut app, Role::Member, &[("ada", Role::Admin)]);
    let toast = |app: &EntmootApp| app.status_toast.as_ref().map(|t| t.text.clone());

    let _ = app.update(core_update(ClientUpdate::KickedFromVoice {
        channel_id: "lounge".into(),
        by_user_id: "ada".into(),
    }));
    let _ = app.update(core_update(ClientUpdate::VoiceLeft));
    assert_eq!(toast(&app).as_deref(), Some("ADA removed you from Lounge."));
    assert_eq!(app.connected.as_ref().unwrap().active_voice_channel, None);

    let _ = app.update(core_update(ClientUpdate::MovedToAfk {
        channel_name: "Sleeping".into(),
        idle: Duration::from_secs(15 * 60 + 20),
    }));
    assert_eq!(
        toast(&app).as_deref(),
        Some("Moved to Sleeping after 15 minutes without speaking.")
    );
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
    let uri = InviteUri::new(
        "10.0.0.1",
        4433,
        Some(CertFingerprint::from_bytes([7u8; 32])),
        Some("inv_abc".into()),
    );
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

    let _ = app.update(core_update(ClientUpdate::Disconnected { reason: None }));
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
fn admins_manage_members_and_owners_anyone_but_themselves() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(connected_to("10.0.0.1"));
    let member = |id: &str, role: Role| UserInfo {
        id: id.into(),
        display_name: id.into(),
        role: role as i32,
        ..UserInfo::default()
    };
    let conn = app.connected.as_mut().unwrap();
    conn.self_user = member("me", Role::Admin);
    conn.users = vec![
        member("me", Role::Admin),
        member("max", Role::Member),
        member("ada", Role::Admin),
        member("olive", Role::Owner),
    ];

    assert!(conn.can_manage_member("max"));
    assert_eq!(conn.assignable_roles("max"), [Role::Member, Role::Admin]);
    for other in ["ada", "olive", "me", "nobody"] {
        assert!(!conn.can_manage_member(other), "{other}");
        assert!(conn.assignable_roles(other).is_empty(), "{other}");
    }

    conn.self_user.role = Role::Owner as i32;
    assert!(conn.can_manage_member("olive"));
    assert_eq!(
        conn.assignable_roles("ada"),
        [Role::Member, Role::Admin, Role::Owner]
    );
    assert!(!conn.can_manage_member("me"));

    conn.self_user.role = Role::Member as i32;
    assert!(!conn.can_manage_member("max"));
}

#[test]
fn removing_a_member_asks_first() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let conn = app.connected.as_mut().unwrap();
    conn.self_user.id = "me".into();
    conn.self_user.role = Role::Admin as i32;
    conn.users = vec![
        UserInfo {
            id: "max".into(),
            display_name: "Max".into(),
            ..UserInfo::default()
        },
        UserInfo {
            id: "olive".into(),
            role: Role::Owner as i32,
            ..UserInfo::default()
        },
    ];
    sent_commands(&mut rx);

    // Asking about an owner does nothing for an admin.
    let _ = app.update(Message::AskRemoveMember {
        user_id: "olive".into(),
        ban: true,
    });
    assert!(app.connected.as_ref().unwrap().confirm_removal.is_none());

    // The profile card closes for the dialog, which says what happens; cancelling sends nothing.
    let _ = app.update(Message::ShowProfile(Some("max".into())));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::AskRemoveMember {
        user_id: "max".into(),
        ban: true,
    });
    let conn = app.connected.as_ref().unwrap();
    assert!(conn.profile.is_none());
    assert!(conn.confirm_removal.as_ref().is_some_and(|c| c.ban));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::CancelRemoveMember);
    assert!(sent_commands(&mut rx).is_empty());

    let _ = app.update(Message::AskRemoveMember {
        user_id: "max".into(),
        ban: false,
    });
    let _ = app.update(Message::ConfirmRemoveMember);
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::RemoveMember { user_id, ban: false }] if user_id == "max"
        ),
        "{sent:?}"
    );
    assert!(app.connected.as_ref().unwrap().confirm_removal.is_none());

    // Roles we may not give are not sent.
    let _ = app.update(Message::SetMemberRole {
        user_id: "max".into(),
        role: Role::Owner,
    });
    let _ = app.update(Message::SetMemberRole {
        user_id: "max".into(),
        role: Role::Admin,
    });
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::SetMemberRole { user_id, role: Role::Admin }] if user_id == "max"
        ),
        "{sent:?}"
    );
}

#[test]
fn the_invites_and_bans_dialog_lists_both_and_closes_when_we_are_demoted() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let me = UserInfo {
        id: "me".into(),
        role: Role::Admin as i32,
        online: true,
        ..UserInfo::default()
    };
    app.connected.as_mut().unwrap().self_user = me.clone();
    sent_commands(&mut rx);

    let _ = app.update(Message::ShowServerMenu(true));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ShowAdminDialog(true));
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::ListInvites, ClientCommand::ListBans]
        ),
        "{sent:?}"
    );
    let _ = app.view(app.main_window);

    let invite = ListedInvite {
        info: InviteInfo {
            code: "abcdefghijkl".into(),
            max_uses: 5,
            uses: 2,
            expires_at_ms: Some(i64::MAX),
            created_by_user_id: Some("me".into()),
            ..InviteInfo::default()
        },
        uri: InviteUri::new("10.0.0.1", 4433, None, Some("abcdefghijkl".into())),
    };
    let _ = app.update(core_update(ClientUpdate::InvitesListed(vec![invite])));
    let _ = app.update(core_update(ClientUpdate::BansListed(vec![BanInfo {
        user_id: "max".into(),
        display_name: "Max".into(),
        banned_at_ms: 1_700_000_000_000,
        ..BanInfo::default()
    }])));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ShowAdminTab(AdminTab::Bans));
    let _ = app.view(app.main_window);
    let dialog = app
        .connected
        .as_ref()
        .unwrap()
        .admin_dialog
        .as_ref()
        .unwrap();
    assert_eq!(dialog.tab, AdminTab::Bans);
    assert_eq!(dialog.invites.as_ref().map(Vec::len), Some(1));
    assert_eq!(dialog.bans.as_ref().map(Vec::len), Some(1));

    let _ = app.update(Message::Unban("max".into()));
    let _ = app.update(Message::RevokeInvite("abcdefghijkl".into()));
    let sent = sent_commands(&mut rx);
    assert!(
        matches!(
            sent.as_slice(),
            [ClientCommand::Unban { user_id }, ClientCommand::RevokeInvite { code }]
                if user_id == "max" && code == "abcdefghijkl"
        ),
        "{sent:?}"
    );

    // Made a member, we lose the dialog.
    let _ = app.update(core_update(ClientUpdate::UserUpdated(UserInfo {
        role: Role::Member as i32,
        ..me
    })));
    assert!(app.connected.as_ref().unwrap().admin_dialog.is_none());
    let _ = app.update(Message::ShowAdminDialog(true));
    assert!(app.connected.as_ref().unwrap().admin_dialog.is_none());
    assert!(sent_commands(&mut rx).is_empty());
}

#[test]
fn an_invite_made_in_invites_and_bans_joins_its_list() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    app.connected.as_mut().unwrap().self_user.role = Role::Owner as i32;
    let _ = app.update(Message::ShowAdminDialog(true));
    sent_commands(&mut rx);

    let _ = app.update(Message::CreateInvitePressed);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CreateInvite { .. }]
    ));
    let _ = app.update(core_update(ClientUpdate::InviteCreated {
        uri: InviteUri::new("10.0.0.1", 4433, None, Some("inv_abc".into())),
    }));
    // The list is fetched again instead of the invite card showing behind the dialog.
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::ListInvites]
    ));
    assert_eq!(app.connected.as_ref().unwrap().latest_invite, None);
    let _ = app.view(app.main_window);
}

#[test]
fn being_removed_or_banned_is_explained() {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(core_update(ClientUpdate::LeftServer {
        server_name: "Friends".into(),
        saved_servers: Vec::new(),
        departure: Departure::Banned,
    }));
    assert_eq!(
        app.error_banner.as_deref(),
        Some("You were banned from Friends.")
    );
    let _ = app.update(core_update(ClientUpdate::LeftServer {
        server_name: "Friends".into(),
        saved_servers: Vec::new(),
        departure: Departure::Removed,
    }));
    assert_eq!(
        app.error_banner.as_deref(),
        Some("You were removed from Friends. A new invite brings you back.")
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
        matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host == "10.0.0.1"),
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
fn the_background_server_is_dropped_when_its_call_ends() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(joined_lounge());
    let _ = app.update(watching(7));
    let _ = app.update(connected_to("10.0.0.2"));

    // Losing the viewed server leaves the call alone.
    let _ = app.update(core_update(ClientUpdate::Disconnected { reason: None }));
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

fn sent_commands(rx: &mut mpsc::UnboundedReceiver<ClientCommand>) -> Vec<ClientCommand> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn blob(n: u8) -> BlobHash {
    BlobHash::from_bytes([n; 32])
}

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

/// Where each text input sits in the main window's widget tree: the child indexes leading
/// to it, with each node's state tag. Widget state, focus included, survives a new view
/// only where this path stays the same.
fn text_input_paths(app: &EntmootApp) -> Vec<Vec<(usize, iced::advanced::widget::tree::Tag)>> {
    use iced::advanced::widget::Tree;

    fn walk(
        tree: &Tree,
        input: iced::advanced::widget::tree::Tag,
        path: &mut Vec<(usize, iced::advanced::widget::tree::Tag)>,
        found: &mut Vec<Vec<(usize, iced::advanced::widget::tree::Tag)>>,
    ) {
        if tree.tag == input {
            found.push(path.clone());
        }
        for (index, child) in tree.children.iter().enumerate() {
            path.push((index, child.tag));
            walk(child, input, path, found);
            path.pop();
        }
    }

    let probe: iced::Element<'_, Message> = iced::widget::text_input("", "").into();
    let input = Tree::new(&probe).tag;
    let view = app.view(app.main_window);
    let mut found = Vec::new();
    walk(&Tree::new(&view), input, &mut Vec::new(), &mut found);
    found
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
    let _ = app.update(Message::MentionKey(MentionKey::Next));
    let _ = app.update(Message::SendChat);
    assert_eq!(draft(&app), "hi @Alex ");
    assert!(sent_commands(&mut rx).is_empty());
    assert_eq!(suggested(&app), None);

    // Esc hides the suggestions until the draft changes; Tab picks too.
    let _ = app.update(Message::ChatDraftChanged("hi @Alex and @b".into()));
    let _ = app.update(Message::EscapePressed);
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
        before_message_id: None,
        messages: vec![entmoot_proto::wire::ChatMessage {
            id: "m1".into(),
            channel_id: "general".into(),
            attachments: vec![photo.clone(), notes.clone()],
            ..Default::default()
        }],
        has_more: false,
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
    use std::time::Duration;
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
fn views_and_titles_render_for_grid_spotlight_popout_and_fullscreen() {
    let mut app = connected_app();
    let _ = app.update(watching(1));
    let _ = app.update(watching(2));
    let _ = app.update(watching(3));

    // Main window renders in Grid and Spotlight + Filmstrip modes.
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SetVideoLayout(VideoLayout::Spotlight));
    assert_eq!(app.video_stage.spotlight_track, Some(1));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SpotlightStream(3));
    assert_eq!(app.video_stage.spotlight_track, Some(3));
    let _ = app.update(Message::ToggleFilmstrip);
    let _ = app.view(app.main_window);

    // Popout window renders in Spotlight, Grid, and Fullscreen modes with a distinct title.
    let _ = app.update(Message::OpenPopoutWindow);
    let popout = app.popout_window.expect("popout should open");
    assert!(app.title(popout).contains("Entmoot"));
    assert_ne!(app.title(popout), app.title(app.main_window));
    let _ = app.view(app.main_window);
    let _ = app.view(popout);

    let _ = app.update(Message::SetVideoLayout(VideoLayout::Grid));
    let _ = app.view(popout);

    let _ = app.update(Message::ToggleStreamFullscreen(2));
    let _ = app.view(popout);
}

#[test]
fn own_streams_can_be_hidden_and_shown_without_stopping() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(joined_lounge());

    let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
    let screen_info = VideoStreamInfo {
        video_track_id: 10,
        owner_user_id: self_id.clone(),
        owner_display_name: "Me".into(),
        kind: VideoStreamKind::VideoStreamScreen as i32,
        ..VideoStreamInfo::default()
    };
    let cam_info = VideoStreamInfo {
        video_track_id: 20,
        owner_user_id: self_id,
        owner_display_name: "Me".into(),
        kind: VideoStreamKind::VideoStreamWebcam as i32,
        ..VideoStreamInfo::default()
    };
    let _ = app.update(core_update(ClientUpdate::ScreenShareStarted {
        info: screen_info.clone(),
        backend_label: "test".into(),
        preview: VideoFrameSlot::default(),
    }));
    let _ = app.update(core_update(ClientUpdate::WebcamStarted {
        info: cam_info.clone(),
        backend_label: "test".into(),
        preview: VideoFrameSlot::default(),
    }));
    let _ = app.update(core_update(ClientUpdate::VideoStreamsUpdated(vec![
        screen_info.clone(),
        cam_info.clone(),
    ])));
    let _ = app.update(core_update(ClientUpdate::StreamViewersUpdated {
        track_id: 10,
        user_ids: vec!["alice".into()],
    }));
    sent_commands(&mut rx);

    assert_eq!(
        app.active_video_tracks(),
        [
            (10, VideoStreamKind::VideoStreamScreen),
            (20, VideoStreamKind::VideoStreamWebcam),
        ]
    );
    assert!(app.find_video_slot(10).is_some());
    assert!(!app.connected.as_ref().unwrap().has_hidden_own_stream());

    // Enter spotlight + fullscreen on our screen share, and open popout.
    let _ = app.update(Message::SpotlightStream(10));
    let _ = app.update(Message::OpenPopoutWindow);
    let _ = app.update(Message::ToggleStreamFullscreen(10));
    assert!(app.fullscreen.is_some());
    assert!(app.popout_window.is_some());

    // Hide screen share: leaves fullscreen, moves spotlight to webcam, keeps stream live and
    // sends no stop command to the core.
    let _ = app.update(Message::SetOwnStreamHidden {
        track_id: 10,
        hidden: true,
    });
    assert!(sent_commands(&mut rx).is_empty());
    assert_eq!(app.fullscreen, None);
    assert_eq!(
        app.active_video_tracks(),
        [(20, VideoStreamKind::VideoStreamWebcam)]
    );
    assert_eq!(app.video_stage.spotlight_track, Some(20));
    assert!(app.find_video_slot(10).is_none());
    assert!(app.popout_window.is_some());
    let conn = app.connected.as_ref().unwrap();
    assert!(matches!(
        conn.screen_share,
        LocalVideoState::Live { hidden: true, .. }
    ));
    assert!(conn.has_hidden_own_stream());
    assert_eq!(conn.own_viewer_names(), Some(vec!["alice".into()]));
    let _ = app.view(app.main_window);

    // Hiding the remaining webcam closes the empty popout window.
    let _ = app.update(Message::SetOwnStreamHidden {
        track_id: 20,
        hidden: true,
    });
    assert!(app.active_video_tracks().is_empty());
    assert_eq!(app.popout_window, None);
    let _ = app.view(app.main_window);

    // Showing screen share brings its tile and slot back.
    let _ = app.update(Message::SetOwnStreamHidden {
        track_id: 10,
        hidden: false,
    });
    assert_eq!(
        app.active_video_tracks(),
        [(10, VideoStreamKind::VideoStreamScreen)]
    );
    assert!(app.find_video_slot(10).is_some());
    let _ = app.view(app.main_window);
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

#[test]
fn dragging_voice_users_moves_them_or_joins_for_self() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);

    let voice = |id: &str, name: &str| ChannelInfo {
        id: id.into(),
        name: name.into(),
        kind: ChannelKind::ChannelVoice as i32,
        ..ChannelInfo::default()
    };
    let user = |id: &str, name: &str, role: Role| UserInfo {
        id: id.into(),
        display_name: name.into(),
        role: role as i32,
        online: true,
        ..UserInfo::default()
    };
    {
        let conn = app.connected.as_mut().unwrap();
        conn.self_user = user("me", "Ada", Role::Admin);
        conn.channels = vec![voice("lounge", "Lounge"), voice("gaming", "Gaming")];
        conn.users = vec![
            user("me", "Ada", Role::Admin),
            user("bob", "Bob", Role::Member),
            user("olive", "Olive", Role::Owner),
        ];
        conn.active_voice_channel = Some("lounge".into());
        conn.voice_participants = vec![
            VoiceParticipant {
                user_id: "me".into(),
                display_name: "Ada".into(),
                voice_track_id: 1,
                ..VoiceParticipant::default()
            },
            VoiceParticipant {
                user_id: "bob".into(),
                display_name: "Bob".into(),
                voice_track_id: 2,
                ..VoiceParticipant::default()
            },
            VoiceParticipant {
                user_id: "olive".into(),
                display_name: "Olive".into(),
                voice_track_id: 3,
                ..VoiceParticipant::default()
            },
        ];
    }
    sent_commands(&mut rx);

    // Admin cannot drag an Owner.
    let _ = app.update(Message::VoiceUserDragStarted {
        user_id: "olive".into(),
        from_channel_id: "lounge".into(),
    });
    assert!(app.connected.as_ref().unwrap().voice_user_drag.is_none());

    // Dragging Bob onto Gaming sends MoveVoiceUser.
    let _ = app.update(Message::VoiceUserDragStarted {
        user_id: "bob".into(),
        from_channel_id: "lounge".into(),
    });
    let _ = app.update(Message::VoiceUserDragOver("gaming".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::VoiceUserDropped);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::MoveVoiceUser {
            user_id,
            target_channel_id,
        }] if user_id == "bob" && target_channel_id == "gaming"
    ));

    // Leaving the target channel before dropping cancels without sending a command.
    let _ = app.update(Message::VoiceUserDragStarted {
        user_id: "bob".into(),
        from_channel_id: "lounge".into(),
    });
    let _ = app.update(Message::VoiceUserDragOver("gaming".into()));
    let _ = app.update(Message::VoiceUserDragLeave("gaming".into()));
    let _ = app.update(Message::VoiceUserDropped);
    assert!(sent_commands(&mut rx).is_empty());

    // Dragging yourself onto another voice channel sends JoinVoice (works for Members too).
    app.connected.as_mut().unwrap().self_user.role = Role::Member as i32;
    assert!(!app.connected.as_ref().unwrap().can_move_voice_user("bob"));
    assert!(app.connected.as_ref().unwrap().can_move_voice_user("me"));
    let _ = app.update(Message::VoiceUserDragStarted {
        user_id: "me".into(),
        from_channel_id: "lounge".into(),
    });
    let _ = app.update(Message::VoiceUserDragOver("gaming".into()));
    let _ = app.update(Message::VoiceUserDropped);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::JoinVoice { channel_id }] if channel_id == "gaming"
    ));

    // MovedInVoice shows a toast naming who moved us and where.
    let _ = app.update(core_update(ClientUpdate::MovedInVoice {
        channel_id: "gaming".into(),
        by_user_id: "olive".into(),
    }));
    assert_eq!(
        app.status_toast.as_ref().map(|t| t.text.as_str()),
        Some("Olive moved you to Gaming.")
    );
}
