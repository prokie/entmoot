use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use entmoot_client_core::{ClientError, ClientIdentity, ClientSession};
use entmoot_net::framing::{read_proto, write_proto};
use entmoot_net::tls::TlsTrustMode;
use entmoot_net::transport::{build_client_config, create_client_endpoint};
use entmoot_proto::PROTOCOL_VERSION;
use entmoot_proto::invite::{CertFingerprint, InviteUri};
use entmoot_proto::wire::{
    AuthErrorCode, ChannelKind, ClientAuth, ClientCapabilities, ClientHello, Role,
    ServerAuthResponse, ServerChallenge, VideoCodec, server_auth_response,
};
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;

fn test_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        supported_video_decoders: vec![
            VideoCodec::Av1 as i32,
            VideoCodec::Hevc as i32,
            VideoCodec::H264 as i32,
        ],
        supported_video_encoders: vec![VideoCodec::Av1 as i32, VideoCodec::Hevc as i32],
        max_audio_bitrate_kbps: 256,
    }
}

#[tokio::test]
async fn two_clients_tofu_invite_auth_and_reconnect() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Fangorn".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };

    let server = entmoot_server::start(cfg).await.unwrap();
    let port = server.local_addr().port();
    let owner_uri = server
        .bootstrap_invite_uri()
        .expect("fresh server must mint bootstrap owner invite")
        .clone();
    let server_uri_no_invite = InviteUri::new("127.0.0.1", port, Some(server.fingerprint()), None);

    let alice_id = ClientIdentity::generate();
    let bob_id = ClientIdentity::generate();
    let charlie_id = ClientIdentity::generate();

    // 1. Mismatched TOFU fingerprint must fail before authentication.
    let bad_fp_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(CertFingerprint::from_bytes([0xDE; 32])),
        owner_uri.invite_code.clone(),
    );
    let bad_res =
        ClientSession::connect(&bad_fp_uri, &alice_id, "Alice", test_capabilities()).await;
    assert!(
        matches!(bad_res, Err(ClientError::Connection(_))),
        "mismatched TOFU fingerprint must fail QUIC handshake"
    );

    // 2. Alice claims the bootstrap Owner invite via TOFU-pinned QUIC.
    let mut alice = ClientSession::connect(&owner_uri, &alice_id, "Alice", test_capabilities())
        .await
        .expect("owner auth should succeed");
    assert_eq!(alice.server_name(), "Fangorn");
    assert_eq!(alice.self_user().role, Role::Owner as i32);
    assert_eq!(alice.initial_channels().len(), 2);

    // Alice can ping, create a channel, and mint a single-use Member invite.
    let rtt = alice.ping().await.unwrap();
    assert!(rtt.as_secs() < 5);

    let gaming_ch = alice
        .create_channel("Gaming 4K", ChannelKind::ChannelVoice, 320)
        .await
        .unwrap();
    assert_eq!(gaming_ch.name, "Gaming 4K");

    let member_invite = alice.create_invite(Role::Member, 1, 3600).await.unwrap();
    let bob_uri = InviteUri::new(
        "127.0.0.1",
        port,
        Some(server.fingerprint()),
        Some(member_invite.code.clone()),
    );

    // 3. Unknown client without an invite code is rejected.
    let no_invite_err =
        ClientSession::connect(&server_uri_no_invite, &bob_id, "Bob", test_capabilities())
            .await
            .err()
            .expect("unregistered key without invite must fail");
    assert!(matches!(
        no_invite_err,
        ClientError::AuthRejected {
            code: AuthErrorCode::AuthErrorInviteRequired,
            ..
        }
    ));

    // 4. Bob joins using Alice's single-use Member invite and sees all channels + both users online.
    let mut bob = ClientSession::connect(&bob_uri, &bob_id, "Bob", test_capabilities())
        .await
        .expect("member invite auth should succeed");
    assert_eq!(bob.self_user().role, Role::Member as i32);
    assert_eq!(bob.list_channels().await.unwrap().len(), 3);

    let users = bob.list_users().await.unwrap();
    assert_eq!(users.len(), 2);
    assert!(users.iter().all(|u| u.online));

    // Members can invite people as members, but not as admins or owners.
    let bobs_invite = bob.create_invite(Role::Member, 1, 0).await.unwrap();
    assert_eq!(bobs_invite.role, Role::Member as i32);
    for role in [Role::Admin, Role::Owner] {
        let forbidden = bob.create_invite(role, 1, 0).await.unwrap_err();
        assert!(matches!(
            forbidden,
            ClientError::ServerRejected { ref code, .. } if code == "FORBIDDEN"
        ));
    }

    // 5. Charlie attempting to reuse Bob's single-use invite is rejected as exhausted.
    let exhausted_err =
        ClientSession::connect(&bob_uri, &charlie_id, "Charlie", test_capabilities())
            .await
            .err()
            .expect("reusing single-use invite must fail");
    assert!(matches!(
        exhausted_err,
        ClientError::AuthRejected {
            code: AuthErrorCode::AuthErrorInviteExhausted,
            ..
        }
    ));

    // 6. Alice disconnects and reconnects without an invite (returning Ed25519 identity).
    alice.close().await;
    let alice_reconnected = ClientSession::connect(
        &server_uri_no_invite,
        &alice_id,
        "Alice",
        test_capabilities(),
    )
    .await
    .expect("returning user should authenticate without invite");
    assert_eq!(alice_reconnected.self_user().role, Role::Owner as i32);

    alice_reconnected.close().await;
    bob.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn rejects_corrupted_ed25519_challenge_signature() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "SigCheck".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        ..ServerConfig::default()
    };

    let server = entmoot_server::start(cfg).await.unwrap();
    let owner_code = server.bootstrap_invite_uri().unwrap().invite_code.clone();

    let ep = create_client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let client_cfg = build_client_config(TlsTrustMode::Pinned(server.fingerprint())).unwrap();
    let conn = ep
        .connect_with(client_cfg, server.local_addr(), "localhost")
        .unwrap()
        .await
        .unwrap();

    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_proto(
        &mut send,
        &ClientHello {
            protocol_version: PROTOCOL_VERSION,
            capabilities: None,
        },
    )
    .await
    .unwrap();

    let challenge: ServerChallenge = read_proto(&mut recv).await.unwrap();
    let id = ClientIdentity::generate();
    let nonce = challenge.nonce.as_slice().try_into().unwrap();
    let mut bad_sig = id.sign_auth_challenge(nonce, &server.fingerprint());
    bad_sig[0] ^= 0xFF;

    write_proto(
        &mut send,
        &ClientAuth {
            public_key: id.public_key_bytes().to_vec(),
            signature: bad_sig.to_vec(),
            display_name: "Mallory".to_string(),
            invite_code: owner_code,
        },
    )
    .await
    .unwrap();

    let resp: ServerAuthResponse = read_proto(&mut recv).await.unwrap();
    match resp.result {
        Some(server_auth_response::Result::Err(err)) => {
            assert_eq!(err.code, AuthErrorCode::AuthErrorInvalidSignature as i32);
        }
        other => panic!("expected InvalidSignature error, got {other:?}"),
    }

    conn.close(0u32.into(), b"done");
    server.shutdown().await;
}

#[tokio::test]
async fn closes_idle_and_oversized_unauthenticated_connections() {
    use std::time::Duration;
    use tokio::time::timeout;

    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "HardeningCheck".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().to_path_buf(),
        auth_timeout_ms: 250,
        ..ServerConfig::default()
    };

    let server = entmoot_server::start(cfg).await.unwrap();
    let ep = create_client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let client_cfg = build_client_config(TlsTrustMode::Pinned(server.fingerprint())).unwrap();

    // 1. Idle unauthenticated connection that never opens a control stream must be closed by timeout.
    let idle_conn = ep
        .connect_with(client_cfg.clone(), server.local_addr(), "localhost")
        .unwrap()
        .await
        .unwrap();
    let close_err = timeout(Duration::from_secs(2), idle_conn.closed())
        .await
        .expect("server must close idle unauthenticated connection after auth_timeout_ms");
    assert!(
        matches!(close_err, quinn::ConnectionError::ApplicationClosed(_)),
        "expected ApplicationClosed on auth timeout, got {close_err:?}"
    );

    // 2. Sending a 4-byte length prefix claiming 4 MiB before auth must be rejected immediately.
    let huge_conn = ep
        .connect_with(client_cfg.clone(), server.local_addr(), "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut send, _recv) = huge_conn.open_bi().await.unwrap();
    send.write_all(&(4u32 * 1024 * 1024).to_be_bytes())
        .await
        .unwrap();
    let close_err = timeout(Duration::from_secs(2), huge_conn.closed())
        .await
        .expect("server must reject oversized unauthenticated frame header");
    assert!(
        matches!(close_err, quinn::ConnectionError::ApplicationClosed(_)),
        "expected ApplicationClosed on oversized handshake frame, got {close_err:?}"
    );

    // 3. Sending a valid-sized (12 KiB) length prefix with no body must time out cleanly.
    let slow_conn = ep
        .connect_with(client_cfg, server.local_addr(), "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut send, _recv) = slow_conn.open_bi().await.unwrap();
    send.write_all(&(12u32 * 1024).to_be_bytes()).await.unwrap();
    let close_err = timeout(Duration::from_secs(2), slow_conn.closed())
        .await
        .expect("server must close slowloris unauthenticated connection after auth_timeout_ms");
    assert!(
        matches!(close_err, quinn::ConnectionError::ApplicationClosed(_)),
        "expected ApplicationClosed on slowloris auth timeout, got {close_err:?}"
    );

    server.shutdown().await;
}
