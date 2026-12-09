use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::{
    ChannelChanges, ClientError, ClientIdentity, ClientSession, ServerEvent,
};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ChannelInfo, ChannelKind, ClientCapabilities, Role};
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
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

/// Waits for a pushed channel list that satisfies `pred`; pushes may coalesce, so earlier lists
/// can be skipped.
async fn wait_for_channels(
    session: &mut ClientSession,
    pred: impl Fn(&[ChannelInfo]) -> bool,
) -> Vec<ChannelInfo> {
    next_matching(session, |ev| match ev {
        ServerEvent::ChannelsUpdated(list) if pred(&list) => Some(list),
        _ => None,
    })
    .await
}

fn names(channels: &[ChannelInfo], kind: ChannelKind) -> Vec<&str> {
    channels
        .iter()
        .filter(|c| c.kind == kind as i32)
        .map(|c| c.name.as_str())
        .collect()
}

fn rejection_code(result: Result<impl std::fmt::Debug, ClientError>) -> String {
    match result {
        Err(ClientError::ServerRejected { code, .. }) => code,
        other => panic!("expected a server rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn channel_changes_are_pushed_and_restricted_to_admins() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Channels".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };
    let server = entmoot_server::start(cfg).await.unwrap();
    let port = server.local_addr().port();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();

    let mut alice = ClientSession::connect(
        &owner_uri,
        &ClientIdentity::generate(),
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let invite = alice.create_invite(Role::Member, 1, 0).await.unwrap();
    let bob_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(invite.code),
    );
    let mut bob = ClientSession::connect(
        &bob_uri,
        &ClientIdentity::generate(),
        "Bob",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let general_id = bob.initial_channels()[0].id.clone();

    // A new channel shows up for everyone, its creator included.
    let studio = alice
        .create_channel("  Studio ", ChannelKind::ChannelVoice, 0)
        .await
        .unwrap();
    assert_eq!(
        (studio.name.as_str(), studio.bitrate_cap_kbps),
        ("Studio", 256)
    );
    let has_studio = |list: &[ChannelInfo]| list.iter().any(|c| c.name == "Studio");
    for session in [&mut alice, &mut bob] {
        let list = wait_for_channels(session, has_studio).await;
        assert_eq!(
            names(&list, ChannelKind::ChannelVoice),
            ["Lounge", "Studio"]
        );
    }

    // Renames and moves are pushed in their new order.
    let memes = alice
        .create_channel("memes", ChannelKind::ChannelText, 0)
        .await
        .unwrap();
    alice
        .update_channel(
            &memes.id,
            ChannelChanges {
                name: Some("dank memes".into()),
                position: Some(0),
                ..ChannelChanges::default()
            },
        )
        .await
        .unwrap();
    let list = wait_for_channels(&mut bob, |list| {
        names(list, ChannelKind::ChannelText) == ["dank memes", "general"]
    })
    .await;
    assert_eq!(
        names(&list, ChannelKind::ChannelVoice),
        ["Lounge", "Studio"]
    );

    // Members cannot manage channels, and invalid changes are refused.
    assert_eq!(
        rejection_code(
            bob.create_channel("mine", ChannelKind::ChannelText, 0)
                .await
        ),
        "FORBIDDEN"
    );
    let rename = ChannelChanges {
        name: Some("hijacked".into()),
        ..ChannelChanges::default()
    };
    assert_eq!(
        rejection_code(bob.update_channel(&general_id, rename.clone()).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(bob.delete_channel(&general_id).await),
        "FORBIDDEN"
    );
    let blank = ChannelChanges {
        name: Some("   ".into()),
        ..ChannelChanges::default()
    };
    assert_eq!(
        rejection_code(alice.update_channel(&general_id, blank).await),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        rejection_code(alice.update_channel("missing", rename).await),
        "NOT_FOUND"
    );

    // Deleting a text channel takes its history with it.
    alice
        .send_message(&general_id, "soon gone", None)
        .await
        .unwrap();
    alice.delete_channel(&general_id).await.unwrap();
    wait_for_channels(&mut bob, |list| {
        names(list, ChannelKind::ChannelText) == ["dank memes"]
    })
    .await;
    assert_eq!(
        rejection_code(bob.list_messages(&general_id, None, 10).await),
        "NOT_FOUND"
    );

    // Deleting a voice channel removes everyone in it.
    bob.join_voice(&studio.id, false, false).await.unwrap();
    alice.delete_channel(&studio.id).await.unwrap();
    let (mut saw_list, mut saw_empty) = (false, false);
    while !(saw_list && saw_empty) {
        next_matching(&mut bob, |ev| {
            match ev {
                ServerEvent::ChannelsUpdated(list) if !has_studio(&list) => saw_list = true,
                ServerEvent::VoiceChannelParticipants(update)
                    if update.channel_id == studio.id && update.participants.is_empty() =>
                {
                    saw_empty = true;
                }
                _ => return None,
            }
            Some(())
        })
        .await;
    }
    assert_eq!(
        rejection_code(bob.join_voice(&studio.id, false, false).await),
        "NOT_FOUND"
    );

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
