mod common;

use std::time::Duration;

use common::TestServer;
use entmoot_client_core::{ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::wire::{Role, UserInfo};
use tokio::time::timeout;

/// Next presence update, skipping the other events every client gets.
async fn next_user_update(session: &mut ClientSession) -> UserInfo {
    loop {
        match timeout(Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for UserUpdated")
            .expect("event stream closed unexpectedly")
        {
            ServerEvent::UserUpdated(user) => return user,
            ServerEvent::VoiceChannelParticipants(_) => {}
            other => panic!("expected UserUpdated, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn presence_changes_are_pushed_to_connected_clients() {
    let server = TestServer::start("Presence").await;
    let bob_id = ClientIdentity::generate();

    let mut alice = server.connect_owner("Alice").await;
    let alice_user_id = alice.self_user().id.clone();
    assert_eq!(alice.initial_users().len(), 1);

    // Alice's own connection is announced too, including to herself.
    let update = next_user_update(&mut alice).await;
    assert_eq!(update.id, alice_user_id);
    assert!(update.online);

    // A member who just redeemed an invite shows up for Alice without a refresh.
    let bob_uri = server.invite(&mut alice, 1).await;
    let bob = server.connect(&bob_uri, &bob_id, "Bob").await;
    let bob_user_id = bob.self_user().id.clone();
    let update = next_user_update(&mut alice).await;
    assert_eq!(update.id, bob_user_id);
    assert_eq!(update.display_name, "Bob");
    assert_eq!(update.role, Role::Member as i32);
    assert!(update.online);

    // Bob's last connection closing marks him offline.
    bob.close().await;
    let update = next_user_update(&mut alice).await;
    assert_eq!(update.id, bob_user_id);
    assert_eq!(update.display_name, "Bob");
    assert!(!update.online);

    // Bob coming back under a new name is pushed with that name.
    let bob = server.connect(&server.uri(None), &bob_id, "Robert").await;
    let update = next_user_update(&mut alice).await;
    assert_eq!(update.id, bob_user_id);
    assert_eq!(update.display_name, "Robert");
    assert!(update.online);

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
