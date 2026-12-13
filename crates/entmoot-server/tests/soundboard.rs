//! Integration tests for the server-wide soundboard: audio blob validation, real-time list sync,
//! voice-room playback broadcasts, delete permissions, and blob garbage collection.

mod common;

use std::f32::consts::TAU;
use std::io::Cursor;
use std::time::Duration;

use entmoot_client_core::{ClientIdentity, ClientSession, ServerEvent};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{ChannelKind, voice_room_event};

use common::{TestServer, first_channel, is_stored, rejection_code};

fn make_test_wav(sample_rate: u32, frames: usize) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let sample = ((TAU * 440.0 * t).sin() * 0.4 * i16::MAX as f32).round() as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    let data_len = pcm.len() as u32;
    let riff_len = 36 + data_len;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm);
    out
}

async fn upload_bytes(session: &ClientSession, bytes: &[u8]) -> BlobHash {
    let hash = BlobHash::from_bytes(*blake3::hash(bytes).as_bytes());
    session
        .blob_transport()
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

async fn recv_soundboard_updated(
    session: &mut ClientSession,
) -> Vec<entmoot_proto::wire::SoundboardSoundInfo> {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match session.next_event().await.expect("event stream open") {
                ServerEvent::SoundboardUpdated(sounds) => return sounds,
                _ => continue,
            }
        }
    })
    .await
    .expect("timed out waiting for SoundboardUpdated")
}

async fn recv_soundboard_played(session: &mut ClientSession) -> (String, String) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let ServerEvent::VoiceRoom(ev) = session.next_event().await.expect("event open")
                && let Some(voice_room_event::Event::SoundboardPlayed(played)) = ev.event
            {
                return (played.sound_id, played.triggered_by_user_id);
            }
        }
    })
    .await
    .expect("timed out waiting for SoundboardPlayed")
}

#[tokio::test]
async fn soundboard_upload_sync_play_permissions_and_gc() {
    let server = TestServer::start("Soundboard Test").await;
    let mut owner = server.connect_owner("Owner").await;
    let mut alice = server.connect_member(&mut owner, "Alice").await;
    let mut bob = server.connect_member(&mut owner, "Bob").await;

    assert!(owner.initial_soundboard_sounds().is_empty());

    // Invalid (non-audio) blob is rejected.
    let bad_hash = upload_bytes(&alice, b"hello not audio").await;
    assert_eq!(
        rejection_code(alice.create_soundboard_sound("Bad", "", bad_hash).await),
        "INVALID_ARGUMENT"
    );

    // Audio clip longer than 10 seconds is rejected.
    let long_wav = make_test_wav(8_000, 88_000);
    let long_hash = upload_bytes(&alice, &long_wav).await;
    assert_eq!(
        rejection_code(
            alice
                .create_soundboard_sound("Too Long", "", long_hash)
                .await
        ),
        "INVALID_ARGUMENT"
    );

    // Valid 0.5 s WAV succeeds and pushes SoundboardUpdated to every connected client.
    let wav = make_test_wav(48_000, 24_000);
    let wav_hash = upload_bytes(&alice, &wav).await;
    let created = alice
        .create_soundboard_sound("  Airhorn  ", "📢", wav_hash)
        .await
        .unwrap();
    assert_eq!(created.name, "Airhorn");
    assert_eq!(created.emoji, "📢");
    assert_eq!(created.duration_ms, 500);
    assert_eq!(
        created.created_by_user_id.as_deref(),
        Some(alice.self_user().id.as_str())
    );

    let owner_list = recv_soundboard_updated(&mut owner).await;
    let bob_list = recv_soundboard_updated(&mut bob).await;
    assert_eq!(owner_list.len(), 1);
    assert_eq!(bob_list[0].id, created.id);

    // Newly connecting members receive the soundboard in their initial AuthSuccess snapshot.
    let late_uri = server.invite(&mut owner, 1).await;
    let latecomer = server
        .connect(&late_uri, &ClientIdentity::generate(), "Carol")
        .await;
    assert_eq!(latecomer.initial_soundboard_sounds().len(), 1);
    assert_eq!(latecomer.initial_soundboard_sounds()[0].name, "Airhorn");
    assert_eq!(latecomer.initial_soundboard_sounds()[0].emoji, "📢");
    latecomer.close().await;

    // Playing while not in voice is refused.
    assert_eq!(
        rejection_code(alice.play_soundboard_sound(&created.id).await),
        "FAILED_PRECONDITION"
    );

    // Join the same voice channel: playing broadcasts SoundboardPlayed to everyone in the room.
    let lounge = first_channel(alice.initial_channels(), ChannelKind::ChannelVoice);
    alice.join_voice(&lounge.id, false, false).await.unwrap();
    bob.join_voice(&lounge.id, false, false).await.unwrap();

    alice.play_soundboard_sound(&created.id).await.unwrap();
    let (a_sid, a_by) = recv_soundboard_played(&mut alice).await;
    let (b_sid, b_by) = recv_soundboard_played(&mut bob).await;
    assert_eq!(a_sid, created.id);
    assert_eq!(b_sid, created.id);
    assert_eq!(a_by, alice.self_user().id);
    assert_eq!(b_by, alice.self_user().id);

    // Blob GC keeps the referenced soundboard clip.
    server
        .sweep_unreferenced_blobs(Duration::ZERO)
        .await
        .unwrap();
    assert!(is_stored(&owner.blob_transport(), wav_hash).await);

    // Another regular member (Bob) cannot delete Alice's clip.
    assert_eq!(
        rejection_code(bob.delete_soundboard_sound(&created.id).await),
        "FORBIDDEN"
    );

    // Bob cannot rename it either, and no one can blank its name.
    assert_eq!(
        rejection_code(bob.rename_soundboard_sound(&created.id, "Bob's").await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(alice.rename_soundboard_sound(&created.id, "  ").await),
        "INVALID_ARGUMENT"
    );

    // Alice renames her clip; everyone receives the new name, on the same blob.
    let renamed = alice
        .rename_soundboard_sound(&created.id, " Foghorn ")
        .await
        .unwrap();
    assert_eq!(renamed.name, "Foghorn");
    assert_eq!(renamed.blob_hash, created.blob_hash);
    let bob_list = recv_soundboard_updated(&mut bob).await;
    assert_eq!(bob_list[0].name, "Foghorn");
    assert_eq!(recv_soundboard_updated(&mut owner).await[0].name, "Foghorn");
    assert_eq!(recv_soundboard_updated(&mut alice).await[0].name, "Foghorn");

    // Only Alice (or an Admin/Owner) changes its emoji, which everyone receives.
    assert_eq!(
        rejection_code(bob.set_soundboard_sound_emoji(&created.id, "🦆").await),
        "FORBIDDEN"
    );
    assert_eq!(
        rejection_code(alice.set_soundboard_sound_emoji(&created.id, "🦆 🦆").await),
        "INVALID_ARGUMENT"
    );
    let ducked = alice
        .set_soundboard_sound_emoji(&created.id, "🦆")
        .await
        .unwrap();
    assert_eq!(ducked.emoji, "🦆");
    assert_eq!(ducked.name, "Foghorn");
    assert_eq!(recv_soundboard_updated(&mut bob).await[0].emoji, "🦆");
    assert_eq!(recv_soundboard_updated(&mut owner).await[0].emoji, "🦆");
    assert_eq!(recv_soundboard_updated(&mut alice).await[0].emoji, "🦆");

    // Owner can delete Alice's clip; everyone receives the empty soundboard list.
    owner.delete_soundboard_sound(&created.id).await.unwrap();
    assert!(recv_soundboard_updated(&mut alice).await.is_empty());
    assert!(recv_soundboard_updated(&mut bob).await.is_empty());

    // Once deleted, blob GC sweeps the unreferenced audio blob cleanly.
    server
        .sweep_unreferenced_blobs(Duration::ZERO)
        .await
        .unwrap();
    assert!(!is_stored(&owner.blob_transport(), wav_hash).await);

    alice.close().await;
    bob.close().await;
    owner.close().await;
    server.shutdown().await;
}
