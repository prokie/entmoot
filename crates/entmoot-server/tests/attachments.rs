use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::blobs::upload_file;
use entmoot_client_core::{
    BlobTransport, BlobUploadOutcome, ClientError, ClientIdentity, ClientSession, ServerEvent,
    load_image, save_blob, server_cache_dir,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{
    AttachmentInfo, ChannelKind, ChatMessage, ClientCapabilities, NewAttachment, Role, chat_event,
};
use entmoot_server::config::ServerConfig;
use image::{Delay, Frame, ImageBuffer, ImageFormat, Rgb, Rgba, RgbaImage};
use tempfile::tempdir;
use tokio::time::timeout;

/// The next message created, skipping other events.
async fn next_message_created(session: &mut ClientSession) -> ChatMessage {
    loop {
        let event = timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("timed out waiting for a message")
            .expect("event stream closed unexpectedly");
        if let ServerEvent::Chat(chat) = event
            && let Some(chat_event::Event::MessageCreated(msg)) = chat.event
        {
            return msg;
        }
    }
}

fn rejection_code<T: std::fmt::Debug>(result: Result<T, ClientError>) -> String {
    match result {
        Err(ClientError::ServerRejected { code, .. }) => code,
        other => panic!("expected a server rejection, got {other:?}"),
    }
}

fn attach(hash: BlobHash, filename: &str) -> NewAttachment {
    NewAttachment {
        blake3_hash: hash.to_string(),
        filename: filename.to_string(),
    }
}

#[tokio::test]
async fn uploaded_files_attach_to_messages_with_image_thumbnails() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Attachments".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().join("server"),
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
    let channel_id = alice
        .initial_channels()
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelText as i32)
        .unwrap()
        .id
        .clone();

    // A screenshot, a text file and a file that only claims to be an image.
    let screenshot = dir.path().join("screenshot.png");
    ImageBuffer::from_fn(1600, 900, |x, y| Rgb([(x / 7) as u8, (y / 4) as u8, 128]))
        .save_with_format(&screenshot, ImageFormat::Png)
        .unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "remember the milk").unwrap();
    let fake = dir.path().join("fake.png");
    std::fs::write(&fake, "definitely not a PNG").unwrap();
    let blobs = alice.blob_transport();
    let mut uploaded = Vec::new();
    for path in [&screenshot, &notes, &fake] {
        uploaded.push(upload_file(&blobs, path, |_| {}).await.unwrap());
    }

    // A message can be only attachments; file names lose their directories.
    let sent = alice
        .send_message_with_attachments(
            &channel_id,
            "",
            None,
            vec![
                attach(uploaded[0].hash, "../shots/screenshot.png"),
                attach(uploaded[1].hash, "notes.txt"),
                attach(uploaded[2].hash, "fake.png"),
            ],
        )
        .await
        .unwrap();
    let summary = |a: &AttachmentInfo| {
        (
            a.filename.clone(),
            a.mime_type.clone(),
            a.size_bytes,
            a.width,
            a.height,
            a.thumb_hash.is_some(),
        )
    };
    let summaries: Vec<_> = sent.attachments.iter().map(summary).collect();
    assert_eq!(
        summaries,
        vec![
            (
                "screenshot.png".to_string(),
                "image/png".to_string(),
                uploaded[0].size,
                Some(1600),
                Some(900),
                true
            ),
            (
                "notes.txt".to_string(),
                "text/plain".to_string(),
                uploaded[1].size,
                None,
                None,
                false
            ),
            (
                "fake.png".to_string(),
                "application/octet-stream".to_string(),
                uploaded[2].size,
                None,
                None,
                false
            ),
        ]
    );

    // Bob gets the attachments live and in the history, and can fetch the thumbnail.
    let received = next_message_created(&mut bob).await;
    assert_eq!(received.attachments, sent.attachments);
    let (history, _) = bob.list_messages(&channel_id, None, 10).await.unwrap();
    assert_eq!(history.last().unwrap().attachments, sent.attachments);
    let thumb_hash = BlobHash::parse(sent.attachments[0].thumb_hash.as_ref().unwrap()).unwrap();
    let mut thumbnail = Vec::new();
    bob.blob_transport()
        .download(thumb_hash, &mut thumbnail, |_| {})
        .await
        .unwrap();
    assert_eq!(image::guess_format(&thumbnail).unwrap(), ImageFormat::WebP);
    let thumbnail = image::load_from_memory(&thumbnail).unwrap();
    assert_eq!((thumbnail.width(), thumbnail.height()), (512, 288));

    // An attachment-only message may be edited to have no text.
    alice
        .edit_message(&sent.id, "with a caption")
        .await
        .unwrap();
    alice.edit_message(&sent.id, "  ").await.unwrap();

    // Files must be uploaded first, named by valid hashes, and at most 10.
    let never_uploaded = BlobHash::from_bytes([9; 32]);
    let result = alice
        .send_message_with_attachments(&channel_id, "hi", None, vec![attach(never_uploaded, "x")])
        .await;
    assert_eq!(rejection_code(result), "NOT_FOUND");
    let bad_hash = NewAttachment {
        blake3_hash: "../../entmoot.db".into(),
        filename: "x".into(),
    };
    let result = alice
        .send_message_with_attachments(&channel_id, "hi", None, vec![bad_hash])
        .await;
    assert_eq!(rejection_code(result), "INVALID_ARGUMENT");
    let too_many = vec![attach(uploaded[1].hash, "notes.txt"); 11];
    let result = alice
        .send_message_with_attachments(&channel_id, "hi", None, too_many)
        .await;
    assert_eq!(rejection_code(result), "INVALID_ARGUMENT");

    bob.close().await;
    alice.close().await;
    server.shutdown().await;
}

/// Whether the server still stores blob `hash`.
async fn is_stored(blobs: &BlobTransport, hash: BlobHash) -> bool {
    match blobs.download(hash, &mut Vec::new(), |_| {}).await {
        Ok(_) => true,
        Err(ClientError::ServerRejected { code, .. }) if code == "NOT_FOUND" => false,
        Err(e) => panic!("download failed: {e:?}"),
    }
}

#[tokio::test]
async fn blobs_nothing_uses_are_deleted_after_a_grace_period() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Sweeping".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().join("server"),
        ..ServerConfig::default()
    };
    let server = entmoot_server::start(cfg).await.unwrap();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();
    let mut alice = ClientSession::connect(
        &owner_uri,
        &ClientIdentity::generate(),
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let general = alice
        .initial_channels()
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelText as i32)
        .unwrap()
        .id
        .clone();
    let scratch = alice
        .create_channel("scratch", ChannelKind::ChannelText, 0)
        .await
        .unwrap()
        .id;

    let file = |name: &str, contents: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    let photo = dir.path().join("photo.png");
    ImageBuffer::from_fn(800, 600, |x, y| Rgb([(x / 4) as u8, (y / 3) as u8, 64]))
        .save_with_format(&photo, ImageFormat::Png)
        .unwrap();
    let blobs = alice.blob_transport();
    let upload = async |path: std::path::PathBuf| upload_file(&blobs, &path, |_| {}).await.unwrap();
    let kept = upload(file("kept.txt", "still attached")).await;
    let shared = upload(file("shared.txt", "attached twice")).await;
    let abandoned = upload(file("abandoned.txt", "never sent")).await;
    let in_scratch = upload(file("scratch.txt", "in a deleted channel")).await;
    let photo = upload(photo).await;

    alice
        .send_message_with_attachments(
            &general,
            "",
            None,
            vec![
                attach(kept.hash, "kept.txt"),
                attach(shared.hash, "shared.txt"),
            ],
        )
        .await
        .unwrap();
    let deleted = alice
        .send_message_with_attachments(
            &general,
            "",
            None,
            vec![
                attach(photo.hash, "photo.png"),
                attach(shared.hash, "shared.txt"),
            ],
        )
        .await
        .unwrap();
    let thumb = BlobHash::parse(deleted.attachments[0].thumb_hash.as_ref().unwrap()).unwrap();
    alice.delete_message(&deleted.id).await.unwrap();
    alice
        .send_message_with_attachments(&scratch, "", None, vec![attach(in_scratch.hash, "x")])
        .await
        .unwrap();
    alice.delete_channel(&scratch).await.unwrap();

    // Recent uploads are kept, attached or not.
    let report = server
        .sweep_unreferenced_blobs(Duration::from_secs(3600))
        .await
        .unwrap();
    assert_eq!(report.deleted, 0);
    assert!(is_stored(&blobs, abandoned.hash).await);

    // Past the grace period, only blobs a message still attaches are kept. Deleting the photo
    // frees its thumbnail too.
    let report = server
        .sweep_unreferenced_blobs(Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(report.deleted, 4);
    for (hash, stored) in [
        (kept.hash, true),
        (shared.hash, true),
        (abandoned.hash, false),
        (in_scratch.hash, false),
        (photo.hash, false),
        (thumb, false),
    ] {
        assert_eq!(is_stored(&blobs, hash).await, stored, "{hash}");
    }

    // A deleted blob is uploaded again in full.
    let again = upload(dir.path().join("abandoned.txt")).await;
    assert_eq!(again.outcome, BlobUploadOutcome::Stored);
    assert_eq!(
        server
            .sweep_unreferenced_blobs(Duration::from_secs(3600))
            .await
            .unwrap()
            .deleted,
        0
    );

    alice.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn clients_load_images_through_their_cache_and_save_files() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Viewing".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().join("server"),
        ..ServerConfig::default()
    };
    let server = entmoot_server::start(cfg).await.unwrap();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();
    let mut alice = ClientSession::connect(
        &owner_uri,
        &ClientIdentity::generate(),
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let channel_id = alice
        .initial_channels()
        .iter()
        .find(|c| c.kind == ChannelKind::ChannelText as i32)
        .unwrap()
        .id
        .clone();

    let photo = dir.path().join("photo.png");
    ImageBuffer::from_fn(1600, 900, |x, y| Rgb([(x / 7) as u8, (y / 4) as u8, 128]))
        .save_with_format(&photo, ImageFormat::Png)
        .unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "remember the milk").unwrap();
    let blobs = alice.blob_transport();
    let photo = upload_file(&blobs, &photo, |_| {}).await.unwrap();
    let notes = upload_file(&blobs, &notes, |_| {}).await.unwrap();
    let sent = alice
        .send_message_with_attachments(
            &channel_id,
            "",
            None,
            vec![
                attach(photo.hash, "photo.png"),
                attach(notes.hash, "notes.txt"),
            ],
        )
        .await
        .unwrap();
    let thumb = BlobHash::parse(sent.attachments[0].thumb_hash.as_ref().unwrap()).unwrap();

    // Images are downloaded into the server's cache directory and decoded at their size.
    let cache = server_cache_dir(&dir.path().join("client-cache"), "test-server");
    let thumbnail = load_image(&blobs, &cache, thumb).await.unwrap();
    assert_eq!((thumbnail.width, thumbnail.height), (512, 288));
    assert_eq!(thumbnail.frames[0].rgba.len(), 512 * 288 * 4);
    let full = load_image(&blobs, &cache, photo.hash).await.unwrap();
    assert_eq!((full.width, full.height), (1600, 900));
    let cached_photo = cache.join(photo.hash.shard()).join(photo.hash.to_string());
    assert_eq!(std::fs::metadata(&cached_photo).unwrap().len(), photo.size);

    // Saving copies a cached blob, or downloads one that is not cached.
    let saved_photo = dir.path().join("saved.png");
    save_blob(&blobs, &cache, photo.hash, &saved_photo, |_| {})
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&saved_photo).unwrap(),
        std::fs::read(&cached_photo).unwrap()
    );
    let saved_notes = dir.path().join("saved.txt");
    let mut progress = 0;
    save_blob(&blobs, &cache, notes.hash, &saved_notes, |n| progress = n)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&saved_notes).unwrap(),
        "remember the milk"
    );
    assert_eq!(progress, notes.size);

    // A file that is not an image is not decoded.
    assert!(matches!(
        load_image(&blobs, &cache, notes.hash).await,
        Err(ClientError::ImageDecode(_))
    ));

    // An animated GIF's thumbnail is animated too, with the GIF's frame times.
    let gif = dir.path().join("dance.gif");
    let mut encoder = image::codecs::gif::GifEncoder::new(std::fs::File::create(&gif).unwrap());
    encoder
        .encode_frames([(200, 60), (40, 90), (120, 400)].map(|(red, ms)| {
            let frame = RgbaImage::from_pixel(640, 480, Rgba([red, 0, 0, 255]));
            Frame::from_parts(frame, 0, 0, Delay::from_numer_denom_ms(ms, 1))
        }))
        .unwrap();
    drop(encoder);
    let gif = upload_file(&blobs, &gif, |_| {}).await.unwrap();
    let sent = alice
        .send_message_with_attachments(&channel_id, "", None, vec![attach(gif.hash, "dance.gif")])
        .await
        .unwrap();
    assert_eq!(sent.attachments[0].mime_type, "image/gif");
    let thumb = BlobHash::parse(sent.attachments[0].thumb_hash.as_ref().unwrap()).unwrap();
    let thumbnail = load_image(&blobs, &cache, thumb).await.unwrap();
    assert_eq!((thumbnail.width, thumbnail.height), (400, 300));
    let delays: Vec<Duration> = thumbnail.frames.iter().map(|f| f.delay).collect();
    assert_eq!(delays, [60, 90, 400].map(Duration::from_millis));

    alice.close().await;
    server.shutdown().await;
}
