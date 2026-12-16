mod common;

use std::time::Duration;

use common::{TestServer, first_channel, rejection_code};
use entmoot_client_core::{ClientError, ClientIdentity, ClientSession, MessagePage, ServerEvent};
use entmoot_proto::wire::{AuthErrorCode, ChannelKind, ClientCapabilities, UserInfo};
use tokio::time::timeout;

/// Next membership change: a presence update, or `Err` with the ID of a member who left.
async fn next_member_event(session: &mut ClientSession) -> Result<UserInfo, String> {
    loop {
        match timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("timed out waiting for a member event")
            .expect("event stream closed unexpectedly")
        {
            ServerEvent::UserUpdated(user) => return Ok(user),
            ServerEvent::MemberLeft { user_id, .. } => return Err(user_id),
            ServerEvent::VoiceChannelParticipants(_) | ServerEvent::Chat(_) => {}
            other => panic!("expected a member event, got {other:?}"),
        }
    }
}

/// Skips events until `user_id` is announced online.
async fn wait_online(session: &mut ClientSession, user_id: &str) {
    loop {
        if let Ok(user) = next_member_event(session).await
            && user.id == user_id
            && user.online
        {
            return;
        }
    }
}

#[tokio::test]
async fn members_leave_the_server_and_need_an_invite_to_return() {
    let server = TestServer::start("Leaving").await;
    let returning_uri = server.uri(None);

    let bob_id = ClientIdentity::generate();
    let mut alice = server.connect_owner("Alice").await;
    let alice_user_id = alice.self_user().id.clone();
    wait_online(&mut alice, &alice_user_id).await;

    // The only owner may not leave.
    assert_eq!(rejection_code(alice.leave_server().await), "FORBIDDEN");

    // Bob joins, on two devices, and says something.
    let bob_uri = server.invite(&mut alice, 1).await;
    let mut bob = server.connect(&bob_uri, &bob_id, "Bob").await;
    let bob_user_id = bob.self_user().id.clone();
    wait_online(&mut alice, &bob_user_id).await;
    let mut bob_phone = server.connect(&returning_uri, &bob_id, "Bob").await;
    let general = first_channel(alice.initial_channels(), ChannelKind::ChannelText).id;
    bob.send_message(&general, "goodbye", None).await.unwrap();

    // Bob leaves. Alice sees him go, and his other device is told and then disconnected.
    bob.leave_server().await.unwrap();
    bob.close().await;
    assert_eq!(
        next_member_event(&mut alice).await,
        Err(bob_user_id.clone())
    );
    loop {
        match timeout(Duration::from_secs(5), bob_phone.next_event())
            .await
            .expect("the server must close the other device's connection")
        {
            Some(ServerEvent::MemberLeft { user_id, .. }) => assert_eq!(user_id, bob_user_id),
            Some(_) => {}
            None => break,
        }
    }
    assert!(bob_phone.list_users().await.is_err());

    // He is gone from the member list, without being announced offline, and his message stays.
    let members = alice.list_users().await.unwrap();
    assert_eq!(
        members.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(),
        [alice_user_id.as_str()]
    );
    assert!(
        timeout(Duration::from_millis(300), alice.next_event())
            .await
            .is_err(),
        "nothing more is announced about Bob"
    );
    let messages = alice
        .list_messages(&general, MessagePage::Newest, 10)
        .await
        .unwrap()
        .messages;
    assert_eq!(messages[0].author_id, bob_user_id);
    assert_eq!(messages[0].author_name, "Bob");

    // Coming back takes a new invite, and makes him the same member again.
    let rejoin = ClientSession::connect(
        &returning_uri,
        &bob_id,
        "Bob",
        ClientCapabilities::default(),
    );
    let Err(err) = rejoin.await else {
        panic!("a member who left must need an invite");
    };
    assert!(
        matches!(
            err,
            ClientError::AuthRejected {
                code: AuthErrorCode::AuthErrorInviteRequired,
                ..
            }
        ),
        "{err:?}"
    );
    let bob_uri = server.invite(&mut alice, 1).await;
    let bob = server.connect(&bob_uri, &bob_id, "Bob").await;
    assert_eq!(bob.self_user().id, bob_user_id);
    wait_online(&mut alice, &bob_user_id).await;

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
