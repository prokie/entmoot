//! Voice, video streaming, popout, fullscreen, and voice-user drag tests.

use entmoot_client_core::{ClientCommand, ClientUpdate, VideoFrameSlot};
use entmoot_proto::wire::{
    ChannelInfo, ChannelKind, Role, UserInfo, VideoStreamInfo, VideoStreamKind, VoiceParticipant,
};
use iced::keyboard::{self, Key, Location};
use tokio::sync::mpsc;

use super::{connected_app, core_update, joined_lounge, sent_commands, watching};
use crate::video_stage::{VideoLayout, VideoStageState};
use crate::{ConnectedServerState, EntmootApp, FullscreenState, LocalVideoState, Message};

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
fn a_stream_that_ends_by_itself_says_why() {
    for (kind, stopped, reason) in [
        (
            VideoStreamKind::VideoStreamScreen,
            ClientUpdate::ScreenShareStopped,
            "what you were sharing was closed",
        ),
        (
            VideoStreamKind::VideoStreamWebcam,
            ClientUpdate::WebcamStopped,
            "the camera was disconnected",
        ),
    ] {
        let mut app = connected_app();
        let _ = app.update(core_update(stopped));
        assert!(
            app.status_toast.is_none(),
            "stopping it ourselves says nothing"
        );
        let _ = app.update(core_update(ClientUpdate::StreamSourceClosed(kind)));
        let toast = app.status_toast.as_ref().expect("a reason is shown");
        assert!(toast.text.contains(reason), "{}", toast.text);
    }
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

#[test]
fn soundboard_plays_previews_uploads_renames_and_deletes_by_permission() {
    use std::path::PathBuf;

    use entmoot_proto::MAX_SOUNDBOARD_SOUNDS;
    use entmoot_proto::wire::SoundboardSoundInfo;

    use crate::ServerSettingsPage;

    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);

    // Populate self as a Member and add one own clip + one clip uploaded by another member.
    {
        let conn = app.connected.as_mut().unwrap();
        conn.self_user = UserInfo {
            id: "alice".into(),
            display_name: "Alice".into(),
            role: Role::Member as i32,
            online: true,
            ..UserInfo::default()
        };
    }
    let own_clip = SoundboardSoundInfo {
        id: "s1".into(),
        name: "Airhorn".into(),
        blob_hash: "a".repeat(64),
        duration_ms: 1200,
        created_by_user_id: Some("alice".into()),
        created_at_ms: 1,
        emoji: String::new(),
    };
    let other_clip = SoundboardSoundInfo {
        id: "s2".into(),
        name: "Rimshot".into(),
        blob_hash: "b".repeat(64),
        duration_ms: 800,
        created_by_user_id: Some("bob".into()),
        created_at_ms: 2,
        emoji: String::new(),
    };
    let _ = app.update(core_update(ClientUpdate::SoundboardUpdated(vec![
        own_clip.clone(),
        other_clip.clone(),
    ])));
    let _ = app.update(Message::ShowSoundboard(true));
    assert!(app.connected.as_ref().unwrap().soundboard_open);
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SoundboardFilterChanged("rim".into()));
    assert_eq!(
        app.connected.as_ref().unwrap().soundboard_filter_input,
        "rim"
    );
    app.connected
        .as_mut()
        .unwrap()
        .soundboard_filter_input
        .clear();
    app.connected.as_mut().unwrap().soundboard_name_input = "old draft".into();

    // Previewing plays a clip to us alone, from the modal or Server Settings.
    let _ = app.update(Message::PreviewSoundboardSound("s2".into()));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::PreviewSoundboardSound { sound_id }] if sound_id == "s2"
    ));

    // The modal's Manage button swaps it for Server Settings → Soundboard, where clips are
    // added, renamed and deleted.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Soundboard));
    let conn = app.connected.as_ref().unwrap();
    assert!(!conn.soundboard_open);
    assert_eq!(
        conn.server_settings.as_ref().map(|s| s.page),
        Some(ServerSettingsPage::Soundboard)
    );
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ServerSettingsFilterChanged("air".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    assert_eq!(
        app.connected
            .as_ref()
            .unwrap()
            .server_settings
            .as_ref()
            .map(|s| s.filter.as_str()),
        Some(""),
        "each page's search starts empty"
    );
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Soundboard));

    // Picking a file auto-fills the clip name from its stem, then submits CreateSoundboardSound.
    let _ = app.update(Message::SoundboardFilePicked(Some(PathBuf::from(
        "victory_fanfare.mp3",
    ))));
    assert_eq!(
        app.connected.as_ref().unwrap().soundboard_name_input,
        "victory_fanfare"
    );
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SubmitSoundboardSound);
    assert!(app.connected.as_ref().unwrap().soundboard_uploading);
    let _ = app.view(app.main_window);
    assert!(sent_commands(&mut rx).iter().any(|c| matches!(
        c,
        ClientCommand::CreateSoundboardSound { name, .. } if name == "victory_fanfare"
    )));
    let _ = app.update(core_update(ClientUpdate::SoundboardUploadFinished {
        result: Ok(own_clip.clone()),
    }));
    assert!(!app.connected.as_ref().unwrap().soundboard_uploading);
    assert!(
        app.connected
            .as_ref()
            .unwrap()
            .soundboard_name_input
            .is_empty()
    );

    // Member cannot rename Bob's clip, but can rename her own, starting from its name.
    fn clip_rename(app: &EntmootApp) -> Option<&crate::ClipRename> {
        let settings = app.connected.as_ref()?.server_settings.as_ref()?;
        settings.clip_rename.as_ref()
    }
    let _ = app.update(Message::StartRenameSoundboardSound("s2".into()));
    assert!(clip_rename(&app).is_none());
    let _ = app.update(Message::StartRenameSoundboardSound("s1".into()));
    assert_eq!(clip_rename(&app).map(|r| r.draft.as_str()), Some("Airhorn"));
    let _ = app.view(app.main_window);

    // Saving an unchanged name just closes the field; a blank one keeps it open.
    let _ = app.update(Message::SubmitRenameSoundboardSound);
    assert!(clip_rename(&app).is_none());
    let _ = app.update(Message::StartRenameSoundboardSound("s1".into()));
    let _ = app.update(Message::RenameSoundboardDraftChanged("   ".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SubmitRenameSoundboardSound);
    assert!(clip_rename(&app).is_some());
    assert!(sent_commands(&mut rx).is_empty());

    // Esc cancels the rename, before closing the settings.
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: Key::Named(keyboard::key::Named::Escape),
        modified_key: Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    assert!(clip_rename(&app).is_none());
    assert!(app.connected.as_ref().unwrap().server_settings.is_some());

    // A new name is sent trimmed, and closes the field.
    let _ = app.update(Message::StartRenameSoundboardSound("s1".into()));
    let _ = app.update(Message::RenameSoundboardDraftChanged(" Foghorn ".into()));
    let _ = app.update(Message::SubmitRenameSoundboardSound);
    assert!(clip_rename(&app).is_none());
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::RenameSoundboardSound { sound_id, name }]
            if sound_id == "s1" && name == "Foghorn"
    ));

    // A clip deleted while it is renamed takes its name field with it.
    let _ = app.update(Message::StartRenameSoundboardSound("s1".into()));
    let _ = app.update(core_update(ClientUpdate::SoundboardUpdated(vec![
        other_clip.clone(),
    ])));
    assert!(clip_rename(&app).is_none());
    let _ = app.update(core_update(ClientUpdate::SoundboardUpdated(vec![
        own_clip.clone(),
        other_clip.clone(),
    ])));

    // Member cannot delete Bob's clip, but can delete her own.
    let _ = app.update(Message::DeleteSoundboardSound("s2".into()));
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::DeleteSoundboardSound("s1".into()));
    assert!(sent_commands(&mut rx).iter().any(|c| matches!(
        c,
        ClientCommand::DeleteSoundboardSound { sound_id } if sound_id == "s1"
    )));

    // Playing, muting, and adjusting volume issue the expected core commands.
    let _ = app.update(Message::PlaySoundboardSound("s2".into()));
    let _ = app.update(Message::ToggleSoundboardMuted);
    let _ = app.update(Message::SoundboardVolumeDragged(0.45));
    let _ = app.update(Message::SoundboardVolumeReleased);
    let cmds = sent_commands(&mut rx);
    assert!(cmds.iter().any(|c| matches!(
        c,
        ClientCommand::PlaySoundboardSound { sound_id } if sound_id == "s2"
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, ClientCommand::SetSoundboardMuted(true)))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        ClientCommand::SetSoundboardVolume(v) if (*v - 0.45).abs() < 1e-5
    )));

    // A full soundboard takes no more clips.
    app.connected.as_mut().unwrap().soundboard_sounds = (0..MAX_SOUNDBOARD_SOUNDS)
        .map(|n| SoundboardSoundInfo {
            id: format!("clip{n}"),
            name: format!("Clip {n}"),
            ..other_clip.clone()
        })
        .collect();
    let _ = app.view(app.main_window);

    // Esc closes the soundboard modal, before the settings under it.
    let _ = app.update(Message::ShowSoundboard(true));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
        key: Key::Named(keyboard::key::Named::Escape),
        modified_key: Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    }));
    let conn = app.connected.as_ref().unwrap();
    assert!(!conn.soundboard_open);
    assert!(conn.server_settings.is_some());
}

#[test]
fn clip_icons_are_picked_for_new_clips_and_our_own() {
    use std::path::PathBuf;

    use entmoot_proto::wire::SoundboardSoundInfo;

    use crate::emoji::EmojiTab;
    use crate::{EmojiPicker, EmojiTarget, ServerSettingsPage};

    fn picker(app: &EntmootApp) -> Option<&EmojiPicker> {
        app.connected.as_ref()?.emoji_picker.as_ref()
    }
    let escape = || {
        Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: Key::Named(keyboard::key::Named::Escape),
            modified_key: Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };

    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    app.connected.as_mut().unwrap().self_user = UserInfo {
        id: "alice".into(),
        display_name: "Alice".into(),
        role: Role::Member as i32,
        online: true,
        ..UserInfo::default()
    };
    let own_clip = SoundboardSoundInfo {
        id: "s1".into(),
        name: "Airhorn".into(),
        blob_hash: "a".repeat(64),
        duration_ms: 1200,
        created_by_user_id: Some("alice".into()),
        created_at_ms: 1,
        emoji: String::new(),
    };
    let other_clip = SoundboardSoundInfo {
        id: "s2".into(),
        name: "Quack".into(),
        created_by_user_id: Some("bob".into()),
        emoji: "🦆".into(),
        ..own_clip.clone()
    };
    let _ = app.update(core_update(ClientUpdate::SoundboardUpdated(vec![
        own_clip.clone(),
        other_clip.clone(),
    ])));
    let _ = app.update(Message::ShowSoundboard(true));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Soundboard));

    // Bob's clip keeps its icon: no picker opens for it.
    let _ = app.update(Message::ToggleEmojiPicker(EmojiTarget::Clip("s2".into())));
    assert!(picker(&app).is_none());

    // The new clip's icon is picked in the form, and sent with the clip.
    let _ = app.update(Message::ToggleEmojiPicker(EmojiTarget::NewClip));
    assert_eq!(picker(&app).map(|p| &p.target), Some(&EmojiTarget::NewClip));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::PickEmoji("📢".into()));
    assert!(picker(&app).is_none());
    assert_eq!(app.connected.as_ref().unwrap().soundboard_emoji_input, "📢");
    let _ = app.update(Message::SoundboardFilePicked(Some(PathBuf::from(
        "airhorn.mp3",
    ))));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SubmitSoundboardSound);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CreateSoundboardSound { name, emoji, .. }]
            if name == "airhorn" && emoji == "📢"
    ));
    let _ = app.update(core_update(ClientUpdate::SoundboardUploadFinished {
        result: Ok(own_clip.clone()),
    }));
    assert!(
        app.connected
            .as_ref()
            .unwrap()
            .soundboard_emoji_input
            .is_empty()
    );

    // Our own clip's icon button toggles its picker.
    let own = || Message::ToggleEmojiPicker(EmojiTarget::Clip("s1".into()));
    let _ = app.update(own());
    assert!(picker(&app).is_some());
    let _ = app.update(own());
    assert!(picker(&app).is_none());

    // It opens at its suggestions. A tab shows its category, and clears the search.
    let _ = app.update(own());
    assert_eq!(picker(&app).map(|p| p.tab), Some(EmojiTab::Suggested));
    let _ = app.update(Message::EmojiSearchChanged("duck".into()));
    let _ = app.view(app.main_window);
    let animals = EmojiTab::Group(emojis::Group::AnimalsAndNature);
    let _ = app.update(Message::EmojiTabPicked(animals));
    assert_eq!(picker(&app).map(|p| p.tab), Some(animals));
    assert_eq!(picker(&app).map(|p| p.search.as_str()), Some(""));
    let _ = app.view(app.main_window);

    // Enter on a search finding nothing keeps the picker open; on one finding emoji it sends
    // the first, and closes it.
    let _ = app.update(Message::EmojiSearchChanged("no such emoji".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::SubmitEmojiSearch);
    assert!(picker(&app).is_some());
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::EmojiSearchChanged(" 🎉 ".into()));
    let _ = app.update(Message::SubmitEmojiSearch);
    assert!(picker(&app).is_none());
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetSoundboardSoundEmoji { sound_id, emoji }]
            if sound_id == "s1" && emoji == "🎉"
    ));

    // Removing an icon it does not have sends nothing; removing the one it has sends it empty.
    let _ = app.update(own());
    let _ = app.update(Message::PickEmoji(String::new()));
    assert!(sent_commands(&mut rx).is_empty());
    let party = SoundboardSoundInfo {
        emoji: "🎉".into(),
        ..own_clip.clone()
    };
    let _ = app.update(core_update(ClientUpdate::SoundboardUpdated(vec![
        party.clone(),
        other_clip.clone(),
    ])));
    let _ = app.update(Message::ShowSoundboard(true));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Soundboard));
    let _ = app.update(own());
    let _ = app.view(app.main_window);
    let _ = app.update(Message::PickEmoji(String::new()));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetSoundboardSoundEmoji { sound_id, emoji }]
            if sound_id == "s1" && emoji.is_empty()
    ));

    // A clip deleted while its picker is open takes the picker with it.
    let _ = app.update(own());
    let _ = app.update(core_update(ClientUpdate::SoundboardUpdated(vec![
        other_clip.clone(),
    ])));
    assert!(picker(&app).is_none());

    // Esc closes the picker, before the settings.
    let _ = app.update(Message::ToggleEmojiPicker(EmojiTarget::NewClip));
    let _ = app.update(escape());
    assert!(picker(&app).is_none());
    assert!(app.connected.as_ref().unwrap().server_settings.is_some());
}
