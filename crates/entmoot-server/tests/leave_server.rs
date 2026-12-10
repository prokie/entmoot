use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::{ClientError, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{AuthErrorCode, ChannelKind, ClientCapabilities, Role, UserInfo};
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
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
            ServerEvent::MemberLeft { user_id } => return Err(user_id),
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
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Leaving".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };
    let server = entmoot_server::start(cfg).await.unwrap();
    let port = server.local_addr().port();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();
    let returning_uri = InviteUri::new("127.0.0.1", port, Some(server.fingerprint()), None);
    let invite_uri = |code| InviteUri::new("127.0.0.1", port, Some(server.fingerprint()), code);
    let caps = ClientCapabilities::default;

    let alice_id = ClientIdentity::generate();
    let bob_id = ClientIdentity::generate();
    let mut alice = ClientSession::connect(&owner_uri, &alice_id, "Alice", caps())
        .await
        .unwrap();
    let alice_user_id = alice.self_user().id.clone();
    wait_online(&mut alice, &alice_user_id).await;

    // The only owner may not leave.
    let err = alice.leave_server().await.unwrap_err();
    assert!(
        matches!(&err, ClientError::ServerRejected { code, .. } if code == "FORBIDDEN"),
        "{err:?}"
    );

    // Bob joins, on two devices, and says something.
    let invite = alice.create_invite(Role::Member, 1, 0).await.unwrap();
    let mut bob = ClientSession::connect(&invite_uri(Some(invite.code)), &bob_id, "Bob", caps())
        .await
        .unwrap();
    let bob_user_id = bob.self_user().id.clone();
    wait_online(&mut alice, &bob_user_id).await;
    let mut bob_phone = ClientSession::connect(&returning_uri, &bob_id, "Bob", caps())
        .await
        .unwrap();
    let general = alice
        .initial_channels()
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelText as i32)
        .unwrap()
        .id
        .clone();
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
            Some(ServerEvent::MemberLeft { user_id }) => assert_eq!(user_id, bob_user_id),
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
    let (messages, _) = alice.list_messages(&general, None, 10).await.unwrap();
    assert_eq!(messages[0].author_id, bob_user_id);
    assert_eq!(messages[0].author_name, "Bob");

    // Coming back takes a new invite, and makes him the same member again.
    let Err(err) = ClientSession::connect(&returning_uri, &bob_id, "Bob", caps()).await else {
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
    let invite = alice.create_invite(Role::Member, 1, 0).await.unwrap();
    let bob = ClientSession::connect(&invite_uri(Some(invite.code)), &bob_id, "Bob", caps())
        .await
        .unwrap();
    assert_eq!(bob.self_user().id, bob_user_id);
    wait_online(&mut alice, &bob_user_id).await;

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
