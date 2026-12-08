use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::{ClientError, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::media::{AudioCodecId, AudioPacketHeader};
use entmoot_proto::wire::{
    ChannelKind, ClientCapabilities, Role, VoiceChannelParticipants, VoiceRoomEvent,
    voice_room_event,
};
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
use tokio::time::timeout;

/// Next event, skipping the voice channel participant updates every client gets.
async fn next_voice_room_event(session: &mut ClientSession) -> VoiceRoomEvent {
    loop {
        match timeout(Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for VoiceRoom event")
            .expect("event stream closed unexpectedly")
        {
            ServerEvent::VoiceRoom(ev) => return ev,
            ServerEvent::VoiceChannelParticipants(_) | ServerEvent::UserUpdated(_) => {}
            other => panic!("expected VoiceRoom event, got {other:?}"),
        }
    }
}

/// Next voice channel participant update, skipping voice room events.
async fn next_channel_update(session: &mut ClientSession) -> VoiceChannelParticipants {
    loop {
        match timeout(Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for VoiceChannelParticipants")
            .expect("event stream closed unexpectedly")
        {
            ServerEvent::VoiceChannelParticipants(update) => return update,
            ServerEvent::VoiceRoom(_) | ServerEvent::UserUpdated(_) => {}
            other => panic!("expected VoiceChannelParticipants, got {other:?}"),
        }
    }
}

async fn expect_active_speakers(session: &mut ClientSession, expected: &[String]) {
    let ev = next_voice_room_event(session).await;
    match ev.event {
        Some(voice_room_event::Event::ActiveSpeakers(speakers)) => {
            assert_eq!(speakers.user_ids, expected);
        }
        other => panic!("expected ActiveSpeakers, got {other:?}"),
    }
}

#[tokio::test]
async fn two_client_quic_voice_room_and_datagram_relay() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "VoiceRelay".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };

    let server = entmoot_server::start(cfg).await.unwrap();
    let port = server.local_addr().port();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();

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
    let member_inv = alice.create_invite(Role::Member, 1, 0).await.unwrap();
    let bob_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(member_inv.code),
    );
    let mut bob = ClientSession::connect(&bob_uri, &bob_id, "Bob", ClientCapabilities::default())
        .await
        .unwrap();

    let channels = alice.list_channels().await.unwrap();
    let text_channel = channels
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelText as i32)
        .unwrap();
    let voice_channel = channels
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelVoice as i32)
        .unwrap();

    // 1. Joining a text channel must be rejected.
    let err = alice
        .join_voice(&text_channel.id, false, false)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ClientError::ServerRejected { ref code, .. } if code == "INVALID_ARGUMENT"
    ));

    // 2. Alice and Bob join the voice channel; Alice receives Bob's Joined event.
    let alice_join = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    assert_eq!(alice_join.participants.len(), 1);
    assert_ne!(alice_join.assigned_voice_track_id, 0);

    let bob_join = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    assert_eq!(bob_join.participants.len(), 2);
    assert_ne!(
        bob_join.assigned_voice_track_id,
        alice_join.assigned_voice_track_id
    );

    let ev = next_voice_room_event(&mut alice).await;
    assert_eq!(ev.channel_id, voice_channel.id);
    assert!(matches!(
        ev.event,
        Some(voice_room_event::Event::Joined(p)) if p.user_id == bob.self_user().id
    ));

    // 3. Alice sends a stereo Opus datagram; Bob receives it verbatim without echo to Alice.
    let sent_hdr = AudioPacketHeader {
        flags: AudioPacketHeader::FLAG_STEREO,
        codec: AudioCodecId::Opus,
        track_id: alice_join.assigned_voice_track_id,
        seq: 1,
        timestamp_us: 20_000,
    };
    let sent_payload = b"mock-opus-48khz-stereo-frame";
    alice.send_audio_datagram(sent_hdr, sent_payload).unwrap();

    let (recv_hdr, recv_payload) = timeout(Duration::from_secs(2), bob.recv_audio_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recv_hdr, sent_hdr);
    assert_eq!(recv_payload.as_ref(), sent_payload);

    // Alice should not receive her own audio back.
    assert!(
        timeout(Duration::from_millis(80), alice.recv_audio_datagram())
            .await
            .is_err()
    );

    // 4. Spoofing Bob's track_id must be dropped by the SFU.
    let spoof_hdr = AudioPacketHeader {
        track_id: bob_join.assigned_voice_track_id,
        seq: 2,
        ..sent_hdr
    };
    alice.send_audio_datagram(spoof_hdr, b"spoofed").unwrap();
    assert!(
        timeout(Duration::from_millis(80), bob.recv_audio_datagram())
            .await
            .is_err()
    );

    // 5. Bob deafens; Alice gets StateUpdated and SFU stops forwarding audio to Bob.
    bob.set_voice_state(false, true).await.unwrap();
    let ev = next_voice_room_event(&mut alice).await;
    assert!(matches!(
        ev.event,
        Some(voice_room_event::Event::StateUpdated(p))
            if p.user_id == bob.self_user().id && p.self_deafened
    ));

    let after_deafen = AudioPacketHeader { seq: 3, ..sent_hdr };
    alice
        .send_audio_datagram(after_deafen, b"should-skip-deafened")
        .unwrap();
    assert!(
        timeout(Duration::from_millis(80), bob.recv_audio_datagram())
            .await
            .is_err()
    );

    // 6. Alice speaks: deafened Bob still learns who is talking, and the set empties after the
    //    SFU's hold time.
    let speech_hdr = AudioPacketHeader {
        flags: AudioPacketHeader::FLAG_STEREO | AudioPacketHeader::FLAG_SPEECH,
        seq: 4,
        ..sent_hdr
    };
    alice.send_audio_datagram(speech_hdr, b"speech").unwrap();
    let alice_speaking = vec![alice.self_user().id.clone()];
    expect_active_speakers(&mut bob, &alice_speaking).await;
    expect_active_speakers(&mut alice, &alice_speaking).await;
    expect_active_speakers(&mut bob, &[]).await;
    expect_active_speakers(&mut alice, &[]).await;

    // 7. Alice leaves voice; Bob receives LeftUserId.
    alice.leave_voice().await.unwrap();
    let ev = next_voice_room_event(&mut bob).await;
    assert!(matches!(
        ev.event,
        Some(voice_room_event::Event::LeftUserId(uid)) if uid == alice.self_user().id
    ));

    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn reconnected_client_stays_in_voice_when_old_connection_closes() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "ReconnectVoice".to_string(),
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

    let mut alice_old = ClientSession::connect(
        &owner_uri,
        &alice_id,
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let inv = alice_old.create_invite(Role::Member, 1, 0).await.unwrap();
    let bob_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(inv.code),
    );
    let mut bob = ClientSession::connect(&bob_uri, &bob_id, "Bob", ClientCapabilities::default())
        .await
        .unwrap();

    let voice_channel = alice_old
        .list_channels()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.kind == ChannelKind::ChannelVoice as i32)
        .unwrap();

    let _ = alice_old
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let _ = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    // Alice reconnects on a fresh QUIC connection and rejoins voice while the old connection lingers.
    let mut alice_new = ClientSession::connect(
        &reconnect_uri,
        &alice_id,
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let new_join = alice_new
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    // Old connection finally disconnects: must NOT evict alice_new from voice.
    alice_old.close().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let hdr = AudioPacketHeader {
        flags: AudioPacketHeader::FLAG_STEREO,
        codec: AudioCodecId::Opus,
        track_id: new_join.assigned_voice_track_id,
        seq: 1,
        timestamp_us: 20_000,
    };
    alice_new
        .send_audio_datagram(hdr, b"post-reconnect-audio")
        .unwrap();

    let (recv_hdr, recv_payload) = timeout(Duration::from_secs(2), bob.recv_audio_datagram())
        .await
        .expect("Bob must still receive audio from Alice's reconnected session")
        .unwrap();
    assert_eq!(recv_hdr, hdr);
    assert_eq!(recv_payload.as_ref(), b"post-reconnect-audio");

    alice_new.close().await;
    bob.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn voice_channel_participants_are_visible_without_joining() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "VoiceLobby".to_string(),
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
    let invite = alice.create_invite(Role::Member, 2, 0).await.unwrap();
    let member_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(invite.code),
    );
    let mut carol = ClientSession::connect(
        &member_uri,
        &ClientIdentity::generate(),
        "Carol",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    assert!(carol.initial_voice_channels().is_empty());

    let voice_channel = alice
        .list_channels()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.kind == ChannelKind::ChannelVoice as i32)
        .unwrap();
    let alice_id = alice.self_user().id.clone();

    // Carol is not in voice but sees Alice join, mute and leave.
    alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let update = next_channel_update(&mut carol).await;
    assert_eq!(update.channel_id, voice_channel.id);
    let people: Vec<_> = update.participants.iter().map(|p| &p.user_id).collect();
    assert_eq!(people, vec![&alice_id]);

    // Someone connecting now gets the occupied channel in their auth snapshot.
    let dave = ClientSession::connect(
        &member_uri,
        &ClientIdentity::generate(),
        "Dave",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let snapshot = dave.initial_voice_channels();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].channel_id, voice_channel.id);
    assert_eq!(snapshot[0].participants[0].user_id, alice_id);

    alice.set_voice_state(true, false).await.unwrap();
    let update = next_channel_update(&mut carol).await;
    assert!(update.participants[0].self_muted);

    alice.leave_voice().await.unwrap();
    let update = next_channel_update(&mut carol).await;
    assert_eq!(update.channel_id, voice_channel.id);
    assert!(update.participants.is_empty());

    alice.close().await;
    carol.close().await;
    dave.close().await;
    server.shutdown().await;
}
