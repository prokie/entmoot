use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::blobs::upload_file;
use entmoot_client_core::{ClientError, ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{
    AttachmentInfo, ChannelKind, ChatMessage, ClientCapabilities, NewAttachment, Role, chat_event,
};
use entmoot_server::config::ServerConfig;
use image::{ImageBuffer, ImageFormat, Rgb};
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
