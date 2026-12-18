//! Participant menus, voice moderation, member roles, removals, and Server Settings → Invites &
//! Bans tests.

use std::time::Duration;

use entmoot_client_core::{ClientCommand, ClientUpdate, Departure, ListedInvite};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{BanInfo, InviteInfo, Role, UserInfo};
use iced::keyboard::{self, Key, Location};
use tokio::sync::mpsc;

use super::{connected_app, connected_to, core_update, in_voice_with, sent_commands};
use crate::{EntmootApp, MenuPlace, Message, ParticipantMenu, ServerSettingsPage};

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
fn making_someone_an_owner_asks_first() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    in_voice_with(&mut app, Role::Owner, &[("ann", Role::Member)]);
    let confirming = |app: &EntmootApp| app.connected.as_ref().unwrap().confirm_owner.clone();
    let make = |role| Message::SetMemberRole {
        user_id: "ann".into(),
        role,
    };

    // Admin takes one click.
    let _ = app.update(make(Role::Admin));
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetMemberRole {
            role: Role::Admin,
            ..
        }]
    ));

    // Owner asks over the profile card, which Cancel and Esc go back to.
    let _ = app.update(Message::ShowProfile(Some("ann".into())));
    let _ = app.update(make(Role::Owner));
    assert_eq!(confirming(&app).as_deref(), Some("ann"));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::CancelMakeOwner);
    assert_eq!(confirming(&app), None);
    let _ = app.update(make(Role::Owner));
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
    assert_eq!(confirming(&app), None);
    assert_eq!(
        app.connected.as_ref().unwrap().profile.as_deref(),
        Some("ann")
    );
    assert!(sent_commands(&mut rx).is_empty());

    let _ = app.update(make(Role::Owner));
    let _ = app.update(Message::ConfirmMakeOwner);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SetMemberRole { user_id, role: Role::Owner }] if user_id == "ann"
    ));
    assert_eq!(confirming(&app), None);

    // No longer an Owner ourselves, the open dialog closes unsent.
    let _ = app.update(make(Role::Owner));
    let me = app.connected.as_ref().unwrap().self_user.clone();
    let _ = app.update(core_update(ClientUpdate::UserUpdated(UserInfo {
        role: Role::Admin as i32,
        ..me
    })));
    assert_eq!(confirming(&app), None);
    let _ = app.update(Message::ConfirmMakeOwner);
    assert!(sent_commands(&mut rx).is_empty());
}

#[test]
fn invites_and_bans_lists_both_and_hides_when_we_are_demoted() {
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
    let settings = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .server_settings
            .clone()
            .unwrap()
    };

    // The overview lists nothing; Invites & Bans lists both.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::ShowServerSettings(
        ServerSettingsPage::InvitesAndBans,
    ));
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
        uri: InviteUri::try_new("10.0.0.1", 4433, None, Some("abcdefghijkl".into())).unwrap(),
    };
    let _ = app.update(core_update(ClientUpdate::InvitesListed(vec![invite])));
    let _ = app.update(core_update(ClientUpdate::BansListed(vec![BanInfo {
        user_id: "max".into(),
        display_name: "Max".into(),
        banned_at_ms: 1_700_000_000_000,
        ..BanInfo::default()
    }])));
    let _ = app.view(app.main_window);
    let shown = settings(&app);
    assert_eq!(shown.page, ServerSettingsPage::InvitesAndBans);
    assert_eq!(shown.invites.as_ref().map(Vec::len), Some(1));
    assert_eq!(shown.bans.as_ref().map(Vec::len), Some(1));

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

    // Made a member, we are moved to the overview and the lists are dropped.
    let _ = app.update(core_update(ClientUpdate::UserUpdated(UserInfo {
        role: Role::Member as i32,
        ..me
    })));
    let shown = settings(&app);
    assert_eq!(shown.page, ServerSettingsPage::Overview);
    assert!(shown.invites.is_none() && shown.bans.is_none());
    let _ = app.update(Message::ShowServerSettings(
        ServerSettingsPage::InvitesAndBans,
    ));
    assert_eq!(settings(&app).page, ServerSettingsPage::Overview);
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.view(app.main_window);
}

#[test]
fn an_invite_made_in_invites_and_bans_joins_its_list() {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    app.connected.as_mut().unwrap().self_user.role = Role::Owner as i32;
    let _ = app.update(Message::ShowServerSettings(
        ServerSettingsPage::InvitesAndBans,
    ));
    sent_commands(&mut rx);

    // Owners pick how long it lasts, beyond the day Members are limited to.
    let _ = app.update(Message::InviteExpiryPicked(0));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::CreateInvitePressed);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::CreateInvite {
            expires_in_secs: 0,
            ..
        }]
    ));
    let _ = app.update(core_update(ClientUpdate::InviteCreated {
        uri: InviteUri::try_new("10.0.0.1", 4433, None, Some("inv_abc".into())).unwrap(),
    }));
    // The list is fetched again instead of the invite card showing above the page.
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::ListInvites]
    ));
    assert_eq!(app.connected.as_ref().unwrap().latest_invite, None);
    let _ = app.view(app.main_window);
}

#[test]
fn the_member_list_filters_and_moderates_whom_we_may() {
    let mut app = connected_app();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    in_voice_with(
        &mut app,
        Role::Admin,
        &[("ann", Role::Member), ("olive", Role::Owner)],
    );
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    let _ = app.view(app.main_window);

    // The filter is kept until the settings close, and an empty result draws too.
    let _ = app.update(Message::ServerSettingsFilterChanged("AN".into()));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ServerSettingsFilterChanged("nobody".into()));
    let _ = app.view(app.main_window);
    let filter = |app: &EntmootApp| {
        app.connected
            .as_ref()
            .unwrap()
            .server_settings
            .as_ref()
            .map(|s| s.filter.clone())
    };
    assert_eq!(filter(&app).as_deref(), Some("nobody"));

    // A member's row opens their profile over the page, and asks before removing them.
    let _ = app.update(Message::ShowProfile(Some("ann".into())));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::AskRemoveMember {
        user_id: "ann".into(),
        ban: true,
    });
    let _ = app.view(app.main_window);
    let _ = app.update(Message::ConfirmRemoveMember);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::RemoveMember { user_id, ban: true }] if user_id == "ann"
    ));
    assert_eq!(
        app.connected
            .as_ref()
            .unwrap()
            .server_settings
            .as_ref()
            .map(|s| s.page),
        Some(ServerSettingsPage::Members),
        "the page stays open behind the dialogs"
    );

    let _ = app.update(Message::CloseServerSettings);
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Members));
    assert_eq!(filter(&app).as_deref(), Some(""));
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
