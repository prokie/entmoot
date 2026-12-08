use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::{ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ClientCapabilities, Role, UserInfo};
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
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
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Presence".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };
    let server = entmoot_server::start(cfg).await.unwrap();
    let port = server.local_addr().port();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();
    let returning_uri = InviteUri::new("127.0.0.1", port, Some(server.fingerprint()), None);

    let alice_id = ClientIdentity::generate();
    let bob_id = ClientIdentity::generate();

    let mut alice = ClientSession::connect(
        &owner_uri,
        &alice_id,
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let alice_user_id = alice.self_user().id.clone();
    assert_eq!(alice.initial_users().len(), 1);

    // Alice's own connection is announced too, including to herself.
    let update = next_user_update(&mut alice).await;
    assert_eq!(update.id, alice_user_id);
    assert!(update.online);

    // A member who just redeemed an invite shows up for Alice without a refresh.
    let invite = alice.create_invite(Role::Member, 1, 0).await.unwrap();
    let bob_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(invite.code),
    );
    let bob = ClientSession::connect(&bob_uri, &bob_id, "Bob", ClientCapabilities::default())
        .await
        .unwrap();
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
    let bob = ClientSession::connect(
        &returning_uri,
        &bob_id,
        "Robert",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let update = next_user_update(&mut alice).await;
    assert_eq!(update.id, bob_user_id);
    assert_eq!(update.display_name, "Robert");
    assert!(update.online);

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
