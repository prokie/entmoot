mod common;

use std::io::Cursor;
use std::time::Duration;

use common::{TestServer, is_stored, rejection_code};
use entmoot_client_core::{BlobTransport, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::UserInfo;
use image::{ImageBuffer, ImageFormat, Rgb};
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
    let server = TestServer::start("Avatars").await;
    let alice_id = ClientIdentity::generate();
    let mut alice = server
        .connect(&server.owner_uri(), &alice_id, "Alice")
        .await;
    let alice_user_id = alice.self_user().id.clone();
    assert_eq!(alice.self_user().avatar_hash, None);
    let mut bob = server.connect_member(&mut alice, "Bob").await;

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
    let returning = server.connect(&server.uri(None), &alice_id, "Alice").await;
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

/// The next server avatar update received by `session`, skipping other events.
async fn next_server_avatar_update(session: &mut ClientSession) -> Option<String> {
    loop {
        let event = timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("timed out waiting for ServerAvatarUpdated")
            .expect("event stream closed unexpectedly");
        if let ServerEvent::ServerAvatarUpdated(avatar_hash) = event {
            return avatar_hash;
        }
    }
}

#[tokio::test]
async fn admins_set_server_avatar_that_everyone_sees_and_members_cannot() {
    let server = TestServer::start("Server Avatars").await;
    let alice_id = ClientIdentity::generate();
    let mut alice = server
        .connect(&server.owner_uri(), &alice_id, "Alice")
        .await;
    assert_eq!(alice.server_avatar_hash(), None);
    let mut bob = server.connect_member(&mut alice, "Bob").await;
    assert_eq!(bob.server_avatar_hash(), None);

    let mut png = Vec::new();
    ImageBuffer::from_fn(400, 600, |x, y| Rgb([60, (x / 2) as u8, (y / 3) as u8]))
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .unwrap();
    let image = BlobHash::from_bytes(*blake3::hash(&png).as_bytes());

    // Plain members cannot change the server avatar.
    assert_eq!(
        rejection_code(bob.set_server_avatar(Some(image)).await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(bob.set_server_avatar(None).await),
        "FORBIDDEN"
    );

    // Owner must upload the image first.
    assert_eq!(
        rejection_code(alice.set_server_avatar(Some(image)).await),
        "NOT_FOUND"
    );
    let blobs = alice.blob_transport();
    assert_eq!(upload(&blobs, &png).await, image);
    let avatar = alice.set_server_avatar(Some(image)).await.unwrap().unwrap();

    // Everyone connected receives ServerAvatarUpdated and can download the 256x256 WebP.
    assert_eq!(
        next_server_avatar_update(&mut bob).await.as_deref(),
        Some(avatar.as_str())
    );
    let mut webp = Vec::new();
    bob.blob_transport()
        .download(BlobHash::parse(&avatar).unwrap(), &mut webp, |_| {})
        .await
        .unwrap();
    assert_eq!(image::guess_format(&webp).unwrap(), ImageFormat::WebP);
    let decoded = image::load_from_memory(&webp).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (256, 256));

    // Blob GC preserves the server avatar and sweeps the unreferenced source image.
    server
        .sweep_unreferenced_blobs(Duration::ZERO)
        .await
        .unwrap();
    assert!(!is_stored(&blobs, image).await);
    assert!(is_stored(&blobs, BlobHash::parse(&avatar).unwrap()).await);
    // Setting the same source image again is a no-op without re-uploading.
    assert_eq!(
        alice
            .set_server_avatar(Some(image))
            .await
            .unwrap()
            .as_deref(),
        Some(avatar.as_str())
    );

    // Newly connecting clients receive the server avatar hash in AuthSuccess.
    let returning = server.connect(&server.uri(None), &alice_id, "Alice").await;
    assert_eq!(returning.server_avatar_hash(), Some(avatar.as_str()));
    returning.close().await;

    // Removing it broadcasts None and clears it for new connections.
    assert_eq!(alice.set_server_avatar(None).await.unwrap(), None);
    assert_eq!(next_server_avatar_update(&mut bob).await, None);
    let after_remove = server.connect(&server.uri(None), &alice_id, "Alice").await;
    assert_eq!(after_remove.server_avatar_hash(), None);
    after_remove.close().await;

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}
