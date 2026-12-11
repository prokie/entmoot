//! Members renaming themselves while connected.

mod common;

use std::time::Duration;

use common::{TestServer, first_channel, rejection_code};
use entmoot_client_core::{ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::wire::{ChannelKind, UserInfo, voice_room_event};
use tokio::time::timeout;

/// The next profile update of `user_id`, skipping other events.
async fn next_update_of(session: &mut ClientSession, user_id: &str) -> UserInfo {
    loop {
        let event = timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("timed out waiting for UserUpdated")
            .expect("event stream closed unexpectedly");
        if let ServerEvent::UserUpdated(user) = event
            && user.id == user_id
        {
            return user;
        }
    }
}

#[tokio::test]
async fn members_rename_themselves_for_everyone() {
    let server = TestServer::start("Renames").await;
    let alice_id = ClientIdentity::generate();
    let mut alice = server
        .connect(&server.owner_uri(), &alice_id, "Alice")
        .await;
    let alice_user_id = alice.self_user().id.clone();
    let mut bob = server.connect_member(&mut alice, "Bob").await;

    // Names are trimmed, and must then have 1 to 32 characters.
    assert_eq!(alice.set_display_name("  Alicia ").await.unwrap(), "Alicia");
    assert_eq!(
        next_update_of(&mut bob, &alice_user_id).await.display_name,
        "Alicia"
    );
    for invalid in ["   ".to_string(), "a".repeat(33)] {
        assert_eq!(
            rejection_code(alice.set_display_name(&invalid).await),
            "INVALID_ARGUMENT"
        );
    }

    // Joining voice uses the new name, and renames in voice reach the room.
    let channels = alice.list_channels().await.unwrap();
    let voice = first_channel(&channels, ChannelKind::ChannelVoice);
    let joined = alice.join_voice(&voice.id, false, false).await.unwrap();
    assert_eq!(joined.participants[0].display_name, "Alicia");
    bob.join_voice(&voice.id, false, false).await.unwrap();
    alice.set_display_name("Ali").await.unwrap();
    loop {
        let event = timeout(Duration::from_secs(5), bob.next_event())
            .await
            .expect("timed out waiting for the rename in voice")
            .expect("event stream closed unexpectedly");
        if let ServerEvent::VoiceRoom(ev) = event
            && let Some(voice_room_event::Event::StateUpdated(peer)) = ev.event
        {
            assert_eq!(
                (peer.user_id.as_str(), peer.display_name.as_str()),
                (alice_user_id.as_str(), "Ali")
            );
            break;
        }
    }

    // The name is stored: connecting without one keeps it.
    let returning = server.connect(&server.uri(None), &alice_id, "").await;
    assert_eq!(returning.self_user().display_name, "Ali");
    returning.close().await;
}
