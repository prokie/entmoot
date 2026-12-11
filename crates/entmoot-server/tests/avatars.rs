use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::{BlobTransport, ClientError, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ClientCapabilities, Role, UserInfo};
use entmoot_server::config::ServerConfig;
use image::{ImageBuffer, ImageFormat, Rgb};
use tempfile::tempdir;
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

fn rejection_code<T: std::fmt::Debug>(result: Result<T, ClientError>) -> String {
    match result {
        Err(ClientError::ServerRejected { code, .. }) => code,
        other => panic!("expected a server rejection, got {other:?}"),
    }
}

/// Whether the server still stores blob `hash`.
async fn is_stored(blobs: &BlobTransport, hash: BlobHash) -> bool {
    match blobs.download(hash, &mut Vec::new(), |_| {}).await {
        Ok(_) => true,
        Err(ClientError::ServerRejected { code, .. }) if code == "NOT_FOUND" => false,
        Err(e) => panic!("download failed: {e:?}"),
    }
}

/// Uploads `bytes` and returns their hash.
async fn upload(blobs: &BlobTransport, bytes: &[u8]) -> BlobHash {
    let hash = BlobHash::from_bytes(*blake3::hash(bytes).as_bytes());
    blobs
        .upload(
            hash,
            bytes.len() as u64,
            Cursor::new(bytes.to_vec()),
            |_| {},
        )
        .await
        .unwrap();
    hash
}

#[tokio::test]
async fn members_set_avatars_that_everyone_sees() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Avatars".to_string(),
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
    let mut alice = ClientSession::connect(
        &owner_uri,
        &alice_id,
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let alice_user_id = alice.self_user().id.clone();
    assert_eq!(alice.self_user().avatar_hash, None);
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

    let mut png = Vec::new();
    ImageBuffer::from_fn(600, 400, |x, y| Rgb([(x / 3) as u8, (y / 2) as u8, 80]))
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .unwrap();
    let image = BlobHash::from_bytes(*blake3::hash(&png).as_bytes());

    // The image has to be uploaded first.
    assert_eq!(
        rejection_code(alice.set_avatar(Some(image)).await),
        "NOT_FOUND"
    );
    let blobs = alice.blob_transport();
    assert_eq!(upload(&blobs, &png).await, image);
    let avatar = alice.set_avatar(Some(image)).await.unwrap().unwrap();

    // Bob sees it, as a small square WebP.
    let update = next_update_of(&mut bob, &alice_user_id).await;
    assert_eq!(update.avatar_hash.as_deref(), Some(avatar.as_str()));
    let mut webp = Vec::new();
    bob.blob_transport()
        .download(BlobHash::parse(&avatar).unwrap(), &mut webp, |_| {})
        .await
        .unwrap();
    assert_eq!(image::guess_format(&webp).unwrap(), ImageFormat::WebP);
    let decoded = image::load_from_memory(&webp).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (256, 256));

    // The avatar outlives the image it was made from, and setting that image again needs no
    // upload.
    server
        .sweep_unreferenced_blobs(Duration::ZERO)
        .await
        .unwrap();
    assert!(!is_stored(&blobs, image).await);
    assert!(is_stored(&blobs, BlobHash::parse(&avatar).unwrap()).await);
    assert_eq!(
        alice.set_avatar(Some(image)).await.unwrap().as_deref(),
        Some(avatar.as_str())
    );

    // Others learn it when connecting, and so do we.
    let returning = ClientSession::connect(
        &returning_uri,
        &alice_id,
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        returning.self_user().avatar_hash.as_deref(),
        Some(avatar.as_str())
    );
    returning.close().await;

    // Files that are not images are refused.
    let notes = upload(&blobs, b"not an image").await;
    assert_eq!(
        rejection_code(alice.set_avatar(Some(notes)).await),
        "INVALID_ARGUMENT"
    );

    // Removing it is pushed too.
    assert_eq!(alice.set_avatar(None).await.unwrap(), None);
    loop {
        if next_update_of(&mut bob, &alice_user_id)
            .await
            .avatar_hash
            .is_none()
        {
            break;
        }
    }
    let users = bob.list_users().await.unwrap();
    let listed = users.iter().find(|u| u.id == alice_user_id).unwrap();
    assert_eq!(listed.avatar_hash, None);

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
