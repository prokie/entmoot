//! Removing members from voice, and the AFK channel setting.

mod common;

use std::time::Duration;

use common::{TestServer, first_channel, rejection_code};
use entmoot_client_core::{ChannelChanges, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::wire::{ChannelInfo, ChannelKind, Role, VoiceRoomEvent, voice_room_event};
use tokio::time::timeout;

/// Waits for the first event `f` maps to `Some`, skipping the rest.
async fn next_matching<T>(
    session: &mut ClientSession,
    mut f: impl FnMut(ServerEvent) -> Option<T>,
) -> T {
    loop {
        let event = timeout(Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for event")
            .expect("event stream closed unexpectedly");
        if let Some(found) = f(event) {
            return found;
        }
    }
}

/// The AFK channels in `channels`, with their timeouts.
fn afk_channels(channels: &[ChannelInfo]) -> Vec<(&str, u32)> {
    channels
        .iter()
        .filter(|c| c.afk_timeout_secs > 0)
        .map(|c| (c.name.as_str(), c.afk_timeout_secs))
        .collect()
}

#[tokio::test]
async fn admins_kick_members_from_voice_but_not_owners() {
    let server = TestServer::start("Moderation").await;
    let mut owner = server.connect_owner("Olive").await;
    let admin_invite = owner.create_invite(Role::Admin, 1, 0).await.unwrap();
    let mut admin = server
        .connect(
            &server.uri(Some(admin_invite.code)),
            &ClientIdentity::generate(),
            "Ada",
        )
        .await;
    let mut member = server.connect_member(&mut owner, "Max").await;
    let lounge = first_channel(member.initial_channels(), ChannelKind::ChannelVoice).id;
    let member_id = member.self_user().id.clone();
    let owner_id = owner.self_user().id.clone();
    let admin_id = admin.self_user().id.clone();

    member.join_voice(&lounge, false, false).await.unwrap();
    owner.join_voice(&lounge, false, false).await.unwrap();

    // Members cannot kick, admins cannot kick owners, and nobody kicks themselves.
    assert_eq!(
        rejection_code(member.kick_from_voice(&owner_id).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(admin.kick_from_voice(&owner_id).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(owner.kick_from_voice(&owner_id).await),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        rejection_code(admin.kick_from_voice("nobody").await),
        "NOT_FOUND"
    );
    assert_eq!(
        rejection_code(admin.kick_from_voice(&admin_id).await),
        "INVALID_ARGUMENT"
    );

    // An admin removes a member: the member is told who did it, the room sees them leave.
    admin.kick_from_voice(&member_id).await.unwrap();
    let by = next_matching(&mut member, |ev| match ev {
        ServerEvent::VoiceRoom(VoiceRoomEvent {
            channel_id,
            event: Some(voice_room_event::Event::Kicked(kicked)),
        }) if channel_id == lounge => Some(kicked.by_user_id),
        _ => None,
    })
    .await;
    assert_eq!(by, admin_id);
    next_matching(&mut owner, |ev| match ev {
        ServerEvent::VoiceRoom(VoiceRoomEvent {
            event: Some(voice_room_event::Event::LeftUserId(uid)),
            ..
        }) if uid == member_id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        rejection_code(admin.kick_from_voice(&member_id).await),
        "NOT_IN_VOICE"
    );

    // Being kicked is not a ban.
    let rejoined = member.join_voice(&lounge, false, false).await.unwrap();
    assert_eq!(rejoined.participants.len(), 2);
    // Owners can kick anyone below them.
    owner.kick_from_voice(&member_id).await.unwrap();

    member.close().await;
    admin.close().await;
    owner.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_server_has_at_most_one_afk_channel() {
    let server = TestServer::start("AFK").await;
    let mut owner = server.connect_owner("Olive").await;
    let mut member = server.connect_member(&mut owner, "Max").await;
    let lounge = first_channel(owner.initial_channels(), ChannelKind::ChannelVoice).id;
    let general = first_channel(owner.initial_channels(), ChannelKind::ChannelText).id;
    let afk = owner
        .create_channel("AFK", ChannelKind::ChannelVoice, 64)
        .await
        .unwrap();
    assert_eq!(afk.afk_timeout_secs, 0);

    let afk_after = |secs| ChannelChanges {
        afk_timeout_secs: Some(secs),
        ..ChannelChanges::default()
    };
    let changed = owner.update_channel(&lounge, afk_after(300)).await.unwrap();
    assert_eq!(changed.afk_timeout_secs, 300);
    // Picking another channel takes the role from the first, and everyone hears of it.
    owner.update_channel(&afk.id, afk_after(900)).await.unwrap();
    next_matching(&mut member, |ev| match ev {
        ServerEvent::ChannelsUpdated(list) if afk_channels(&list) == [("AFK", 900)] => Some(()),
        _ => None,
    })
    .await;

    // Text channels never become one, timeouts are a minute to a day, and members can't pick.
    let text = owner
        .update_channel(&general, afk_after(300))
        .await
        .unwrap();
    assert_eq!(text.afk_timeout_secs, 0);
    assert_eq!(
        rejection_code(owner.update_channel(&afk.id, afk_after(30)).await),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        rejection_code(member.update_channel(&afk.id, afk_after(0)).await),
        "FORBIDDEN"
    );
    let cleared = owner.update_channel(&afk.id, afk_after(0)).await.unwrap();
    assert_eq!(cleared.afk_timeout_secs, 0);

    member.close().await;
    owner.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn admins_move_members_between_voice_channels_but_not_owners() {
    let server = TestServer::start("MoveVoice").await;
    let mut owner = server.connect_owner("Olive").await;
    let admin_invite = owner.create_invite(Role::Admin, 1, 0).await.unwrap();
    let mut admin = server
        .connect(
            &server.uri(Some(admin_invite.code)),
            &ClientIdentity::generate(),
            "Ada",
        )
        .await;
    let mut member = server.connect_member(&mut owner, "Max").await;
    let lounge = first_channel(owner.initial_channels(), ChannelKind::ChannelVoice).id;
    let general = first_channel(owner.initial_channels(), ChannelKind::ChannelText).id;
    let gaming = owner
        .create_channel("Gaming", ChannelKind::ChannelVoice, 0)
        .await
        .unwrap()
        .id;
    let member_id = member.self_user().id.clone();
    let owner_id = owner.self_user().id.clone();
    let admin_id = admin.self_user().id.clone();

    member.join_voice(&lounge, false, false).await.unwrap();
    owner.join_voice(&lounge, false, false).await.unwrap();

    // Permissions and validation checks.
    assert_eq!(
        rejection_code(member.move_voice_user(&owner_id, &gaming).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(admin.move_voice_user(&owner_id, &gaming).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(owner.move_voice_user(&owner_id, &gaming).await),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        rejection_code(admin.move_voice_user("nobody", &gaming).await),
        "NOT_FOUND"
    );
    assert_eq!(
        rejection_code(admin.move_voice_user(&member_id, &general).await),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        rejection_code(admin.move_voice_user(&member_id, "missing-ch").await),
        "NOT_FOUND"
    );

    // Admin moves member to Gaming: member receives VoiceMoved and joins Gaming.
    admin.move_voice_user(&member_id, &gaming).await.unwrap();
    let (target, by) = next_matching(&mut member, |ev| match ev {
        ServerEvent::VoiceRoom(VoiceRoomEvent {
            channel_id,
            event: Some(voice_room_event::Event::Moved(moved)),
        }) if channel_id == lounge => Some((moved.target_channel_id, moved.by_user_id)),
        _ => None,
    })
    .await;
    assert_eq!(target, gaming);
    assert_eq!(by, admin_id);

    // Moving someone not in voice is rejected.
    member.leave_voice().await.unwrap();
    assert_eq!(
        rejection_code(owner.move_voice_user(&member_id, &gaming).await),
        "NOT_IN_VOICE"
    );

    member.close().await;
    admin.close().await;
    owner.close().await;
    server.shutdown().await;
}
