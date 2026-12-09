use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use entmoot_client_core::blobs::{download_file, upload_file};
use entmoot_client_core::{
    BlobTransport, BlobUploadOutcome, ClientError, ClientIdentity, ClientSession,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::ClientCapabilities;
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
use tokio::task::JoinSet;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// `len` pseudo-random bytes derived from `seed`.
fn data(seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    blake3::Hasher::new()
        .update(seed)
        .finalize_xof()
        .fill(&mut out);
    out
}

fn hash_of(data: &[u8]) -> BlobHash {
    BlobHash::from_bytes(*blake3::hash(data).as_bytes())
}

fn rejection_code<T: std::fmt::Debug>(result: Result<T, ClientError>) -> String {
    match result {
        Err(ClientError::ServerRejected { code, .. }) => code,
        other => panic!("expected a server rejection, got {other:?}"),
    }
}

/// Whether the server accepted an upload of `size` bytes: the test stops before sending any,
/// which the client reports as the file ending early.
fn was_accepted(result: Result<BlobUploadOutcome, ClientError>) -> bool {
    match result {
        Err(ClientError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => true,
        Err(ClientError::ServerRejected { code, .. }) if code == "QUOTA_EXCEEDED" => false,
        other => panic!("unexpected upload result {other:?}"),
    }
}

/// Whether the server accepts an upload of `size` bytes within 5 s. An upload the test accepted
/// and abandoned keeps its quota until the server sees the stream reset, a moment after the
/// client gives up on it.
async fn accepted_soon(blobs: &BlobTransport, size: u64) -> bool {
    for _ in 0..100 {
        let probe = blobs.upload(hash_of(b"never sent"), size, &[][..], |_| {});
        if was_accepted(probe.await) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn blobs_upload_deduplicate_download_and_respect_limits() {
    let dir = tempdir().unwrap();
    let cfg = ServerConfig {
        server_name: "Blobs".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        public_host: "127.0.0.1".to_string(),
        data_dir: dir.path().join("server"),
        max_file_size_mb: 2048,
        blob_quota_gb: 1,
        ..ServerConfig::default()
    };
    let blobs_dir = cfg.blobs_dir();
    let server = entmoot_server::start(cfg).await.unwrap();
    let owner_uri = server.bootstrap_invite_uri().unwrap().clone();
    let session = ClientSession::connect(
        &owner_uri,
        &ClientIdentity::generate(),
        "Alice",
        ClientCapabilities::default(),
    )
    .await
    .unwrap();
    let blobs = session.blob_transport();

    // A file is uploaded once; the second upload is recognized and sends nothing.
    let original = data(b"original", 3 * MIB as usize + 123);
    let path = dir.path().join("clip.bin");
    std::fs::write(&path, &original).unwrap();
    let mut last_progress = 0;
    let uploaded = upload_file(&blobs, &path, |sent| last_progress = sent)
        .await
        .unwrap();
    assert_eq!(uploaded.outcome, BlobUploadOutcome::Stored);
    assert_eq!(uploaded.hash, hash_of(&original));
    assert_eq!(uploaded.size, original.len() as u64);
    assert_eq!(last_progress, original.len() as u64);
    let again = upload_file(&blobs, &path, |_| panic!("no bytes should be sent"))
        .await
        .unwrap();
    assert_eq!(again.outcome, BlobUploadOutcome::AlreadyStored);

    // It downloads intact.
    let dest = dir.path().join("downloaded.bin");
    let size = download_file(&blobs, uploaded.hash, &dest, |_| {})
        .await
        .unwrap();
    assert_eq!(size, original.len() as u64);
    assert_eq!(std::fs::read(&dest).unwrap(), original);

    // Bytes that do not match the declared hash are refused and not stored.
    let other = data(b"other", 4096);
    let result = blobs
        .upload(
            hash_of(&other),
            original.len() as u64,
            &original[..],
            |_| {},
        )
        .await;
    assert_eq!(rejection_code(result), "HASH_MISMATCH");
    let mut sink = Vec::new();
    assert_eq!(
        rejection_code(blobs.download(hash_of(&other), &mut sink, |_| {}).await),
        "NOT_FOUND"
    );

    // Size limit, quota (counting the stored file) and empty uploads.
    let free = GIB - original.len() as u64;
    let unsent = hash_of(b"never sent");
    assert_eq!(
        rejection_code(blobs.upload(unsent, 2 * GIB + 1, &[][..], |_| {}).await),
        "TOO_LARGE"
    );
    assert_eq!(
        rejection_code(blobs.upload(unsent, free + 1, &[][..], |_| {}).await),
        "QUOTA_EXCEEDED"
    );
    assert_eq!(
        rejection_code(blobs.upload(unsent, 0, &[][..], |_| {}).await),
        "INVALID_ARGUMENT"
    );

    // The refused upload above and an abandoned one give their quota back.
    assert!(was_accepted(
        blobs.upload(unsent, free, &[][..], |_| {}).await
    ));
    assert!(
        accepted_soon(&blobs, free).await,
        "an abandoned upload kept its quota"
    );
    // That one was abandoned too: until its quota is back, nothing else fits.
    assert!(
        accepted_soon(&blobs, 1).await,
        "an abandoned upload kept its quota"
    );

    // More uploads than the server runs at once queue for a stream instead of failing.
    let mut tasks = JoinSet::new();
    for i in 0..12u8 {
        let blobs = blobs.clone();
        tasks.spawn(async move {
            let bytes = data(&[i], 64 * 1024);
            blobs
                .upload(hash_of(&bytes), bytes.len() as u64, &bytes[..], |_| {})
                .await
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap().unwrap(), BlobUploadOutcome::Stored);
    }

    // A download whose bytes do not match the hash leaves nothing behind.
    let stored = blobs_dir
        .join(uploaded.hash.shard())
        .join(uploaded.hash.to_string());
    let mut corrupted = original.clone();
    corrupted[1000] ^= 0xff;
    std::fs::write(&stored, &corrupted).unwrap();
    let bad_dest = dir.path().join("corrupted.bin");
    assert!(matches!(
        download_file(&blobs, uploaded.hash, &bad_dest, |_| {}).await,
        Err(ClientError::BlobHashMismatch)
    ));
    assert!(!bad_dest.exists());
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    session.close().await;
    server.shutdown().await;
}
