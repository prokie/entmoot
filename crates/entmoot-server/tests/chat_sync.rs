use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::{ClientError, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ChannelKind, ChatEvent, ClientCapabilities, Role, chat_event};
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
use tokio::time::timeout;

/// Next chat event, skipping the presence updates every client gets.
async fn recv_chat_event(session: &mut ClientSession) -> ChatEvent {
    loop {
        match timeout(Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for server event")
            .expect("control event stream closed unexpectedly")
        {
            ServerEvent::Chat(ev) => return ev,
            ServerEvent::UserUpdated(_) => {}
            other => panic!("expected ServerEvent::Chat, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn persistent_chat_realtime_sync_moderation_pagination_and_read_states() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "ChatSyncTest".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };

    let server = entmoot_server::start(cfg).await.unwrap();
    let port = server.local_addr().port();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();
    let reconnect_uri = InviteUri::new("127.0.0.1", port, Some(server.fingerprint()), None);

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
    let inv = alice.create_invite(Role::Member, 1, 0).await.unwrap();
    // Invites carry the server's public address so the app can share them outside localhost.
    assert_eq!(
        (inv.public_host.as_str(), inv.public_port),
        ("127.0.0.1", u32::from(port))
    );
    let bob_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(inv.code),
    );
    let mut bob = ClientSession::connect(&bob_uri, &bob_id, "Bob", ClientCapabilities::default())
        .await
        .unwrap();

    let channels = alice.list_channels().await.unwrap();
    let text_channel = channels
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelText as i32)
        .unwrap()
        .clone();
    let voice_channel = channels
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelVoice as i32)
        .unwrap()
        .clone();

    // 1. Validation: sending to a voice channel or sending empty text is rejected.
    let err = alice
        .send_message(&voice_channel.id, "wrong channel", None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ClientError::ServerRejected { ref code, .. } if code == "INVALID_ARGUMENT"
    ));

    let err = alice
        .send_message(&text_channel.id, "   \n\t  ", None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ClientError::ServerRejected { ref code, .. } if code == "INVALID_ARGUMENT"
    ));

    // 2. Alice sends a message; both Alice and Bob receive live MessageCreated broadcasts.
    let msg1 = alice
        .send_message(&text_channel.id, "Hello **Entmoot**!", None)
        .await
        .unwrap();
    assert_eq!(msg1.channel_id, text_channel.id);
    assert_eq!(msg1.author_id, alice.self_user().id);
    assert_eq!(msg1.author_name, "Alice");
    assert_eq!(msg1.content, "Hello **Entmoot**!");
    assert!(msg1.edited_at_ms.is_none());

    let alice_ev = recv_chat_event(&mut alice).await;
    assert!(matches!(
        alice_ev.event,
        Some(chat_event::Event::MessageCreated(ref m)) if m.id == msg1.id
    ));
    let bob_ev = recv_chat_event(&mut bob).await;
    assert!(matches!(
        bob_ev.event,
        Some(chat_event::Event::MessageCreated(ref m))
            if m.id == msg1.id && m.content == "Hello **Entmoot**!"
    ));

    // 3. Bob replies to Alice's message.
    let reply = bob
        .send_message(&text_channel.id, "Hi Alice!", Some(msg1.id.clone()))
        .await
        .unwrap();
    assert_eq!(reply.reply_to_id.as_deref(), Some(msg1.id.as_str()));

    let alice_ev = recv_chat_event(&mut alice).await;
    assert!(matches!(
        alice_ev.event,
        Some(chat_event::Event::MessageCreated(ref m))
            if m.id == reply.id && m.reply_to_id.as_deref() == Some(msg1.id.as_str())
    ));
    let _ = recv_chat_event(&mut bob).await;

    // 4. Emoji reaction add/stack/remove toggle with live ReactionsUpdated broadcast.
    let reactions = alice.toggle_reaction(&reply.id, "🔥").await.unwrap();
    assert_eq!(reactions.len(), 1);
    assert_eq!(reactions[0].emoji, "🔥");
    assert_eq!(reactions[0].user_ids, vec![alice.self_user().id.clone()]);
    let _ = recv_chat_event(&mut alice).await;
    let bob_ev = recv_chat_event(&mut bob).await;
    assert!(matches!(
        bob_ev.event,
        Some(chat_event::Event::ReactionsUpdated(ref r))
            if r.message_id == reply.id && r.reactions.len() == 1
    ));

    let reactions = bob.toggle_reaction(&reply.id, "🔥").await.unwrap();
    assert_eq!(reactions[0].user_ids.len(), 2);
    let _ = recv_chat_event(&mut bob).await;
    let alice_ev = recv_chat_event(&mut alice).await;
    assert!(matches!(
        alice_ev.event,
        Some(chat_event::Event::ReactionsUpdated(ref r))
            if r.message_id == reply.id && r.reactions[0].user_ids.len() == 2
    ));

    let reactions = alice.toggle_reaction(&reply.id, "🔥").await.unwrap();
    assert_eq!(reactions.len(), 1);
    assert_eq!(reactions[0].user_ids, vec![bob.self_user().id.clone()]);
    let _ = recv_chat_event(&mut alice).await;
    let _ = recv_chat_event(&mut bob).await;

    // 5. Editing: non-author rejected, author succeeds and broadcasts MessageEdited.
    let err = bob.edit_message(&msg1.id, "tampered").await.unwrap_err();
    assert!(matches!(
        err,
        ClientError::ServerRejected { ref code, .. } if code == "FORBIDDEN"
    ));

    let edited = alice
        .edit_message(&msg1.id, "Hello **Entmoot** (edited)!")
        .await
        .unwrap();
    assert_eq!(edited.content, "Hello **Entmoot** (edited)!");
    assert!(edited.edited_at_ms.is_some());
    let _ = recv_chat_event(&mut alice).await;
    let bob_ev = recv_chat_event(&mut bob).await;
    assert!(matches!(
        bob_ev.event,
        Some(chat_event::Event::MessageEdited(ref m))
            if m.id == msg1.id
                && m.content == "Hello **Entmoot** (edited)!"
                && m.edited_at_ms.is_some()
    ));

    // 6. Deletion: Member cannot delete Owner's message; Owner can moderate Member's message.
    let err = bob.delete_message(&msg1.id).await.unwrap_err();
    assert!(matches!(
        err,
        ClientError::ServerRejected { ref code, .. } if code == "FORBIDDEN"
    ));

    alice.delete_message(&reply.id).await.unwrap();
    let _ = recv_chat_event(&mut alice).await;
    let bob_ev = recv_chat_event(&mut bob).await;
    assert!(matches!(
        bob_ev.event,
        Some(chat_event::Event::MessageDeleted(ref d))
            if d.message_id == reply.id && d.channel_id == text_channel.id
    ));

    // Mutating a deleted message must fail with NOT_FOUND.
    let err = bob.toggle_reaction(&reply.id, "👍").await.unwrap_err();
    assert!(matches!(
        err,
        ClientError::ServerRejected { ref code, .. } if code == "NOT_FOUND"
    ));

    // 7. ULID cursor pagination in chronological order.
    let mut sent_ids = vec![msg1.id.clone()];
    for idx in 2..=5 {
        let m = alice
            .send_message(&text_channel.id, format!("message-{idx}"), None)
            .await
            .unwrap();
        sent_ids.push(m.id);
        let _ = recv_chat_event(&mut alice).await;
        let _ = recv_chat_event(&mut bob).await;
    }

    let (page1, has_more1) = bob.list_messages(&text_channel.id, None, 2).await.unwrap();
    assert!(has_more1);
    assert_eq!(page1.len(), 2);
    assert_eq!(page1[0].id, sent_ids[3]);
    assert_eq!(page1[1].id, sent_ids[4]);

    let (page2, has_more2) = bob
        .list_messages(&text_channel.id, Some(page1[0].id.clone()), 2)
        .await
        .unwrap();
    assert!(has_more2);
    assert_eq!(page2.len(), 2);
    assert_eq!(page2[0].id, sent_ids[1]);
    assert_eq!(page2[1].id, sent_ids[2]);

    let (page3, has_more3) = bob
        .list_messages(&text_channel.id, Some(page2[0].id.clone()), 2)
        .await
        .unwrap();
    assert!(!has_more3);
    assert_eq!(page3.len(), 1);
    assert_eq!(page3[0].id, sent_ids[0]);
    assert_eq!(page3[0].content, "Hello **Entmoot** (edited)!");

    // 8. MarkRead persists in SQLite and is hydrated in AuthSuccess upon reconnect.
    let latest_id = sent_ids.last().unwrap().clone();
    bob.mark_read(&text_channel.id, &latest_id).await.unwrap();
    bob.close().await;

    let bob_reconnected = ClientSession::connect(
        &reconnect_uri,
        &bob_id,
        "Bob",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let rs = bob_reconnected
        .initial_read_states()
        .iter()
        .find(|r| r.channel_id == text_channel.id)
        .expect("reconnect AuthSuccess must include persisted read_state");
    assert_eq!(rs.last_read_message_id, latest_id);

    bob_reconnected.close().await;
    alice.close().await;
    server.shutdown().await;
}
