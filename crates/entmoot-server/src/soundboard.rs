//! Server-wide soundboard administration: validated clip creation, permission-checked renaming,
//! emoji changes and deletion, and pushing the full soundboard list to every connected session after each change.

use std::fs::File;
use std::io::ErrorKind;
use std::path::Path;

use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{Role, SoundboardSoundInfo};
use entmoot_proto::{
    MAX_SOUNDBOARD_DURATION_MS, MAX_SOUNDBOARD_EMOJI_CHARS, MAX_SOUNDBOARD_FILE_BYTES,
    MAX_SOUNDBOARD_NAME_CHARS, MAX_SOUNDBOARD_SOUNDS, is_valid_soundboard_emoji,
    is_valid_soundboard_name,
};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use tokio::sync::{Mutex, watch};
use tracing::{error, warn};

use crate::blobs::BlobStore;
use crate::db::{Database, SoundboardSoundRow};

const MIN_SAMPLE_RATE: u32 = 8_000;
const MAX_SAMPLE_RATE: u32 = 384_000;

/// Why a soundboard mutation was refused.
#[derive(Debug)]
pub enum SoundboardError {
    /// Sound ID does not exist.
    NotFound,
    /// Caller may not rename or delete this sound.
    Forbidden,
    /// Name, hash, or audio clip failed validation.
    InvalidArgument(String),
    /// Referenced blob was not uploaded (or was swept).
    NotUploaded,
    /// Server reached [`MAX_SOUNDBOARD_SOUNDS`].
    LimitReached,
    /// Database or storage failure.
    Internal(String),
}

impl From<sqlx::Error> for SoundboardError {
    fn from(value: sqlx::Error) -> Self {
        Self::Internal(format!("database: {value}"))
    }
}

impl From<std::io::Error> for SoundboardError {
    fn from(value: std::io::Error) -> Self {
        Self::Internal(format!("blob store: {value}"))
    }
}

/// Manages soundboard clips and publishes the full soundboard list after each change.
pub struct SoundboardDirectory {
    db: Database,
    /// Held from a change until its list is published, so lists go out in order.
    changes: Mutex<()>,
    /// The soundboard list after the latest change.
    updates: watch::Sender<Vec<SoundboardSoundInfo>>,
}

impl SoundboardDirectory {
    /// Creates a directory over the soundboard clips in `db`.
    pub fn new(db: Database) -> Self {
        Self {
            db,
            changes: Mutex::new(()),
            updates: watch::Sender::new(Vec::new()),
        }
    }

    /// Subscribes to soundboard list changes made from now on.
    ///
    /// Subscribe before reading the initial snapshot so no change falls between the two.
    pub fn subscribe(&self) -> watch::Receiver<Vec<SoundboardSoundInfo>> {
        self.updates.subscribe()
    }

    /// Validates an uploaded audio blob, persists the soundboard clip named `name` with `emoji`
    /// (empty for none), and publishes the updated list to every connected session.
    pub async fn create(
        &self,
        blobs: &BlobStore,
        name: &str,
        emoji: &str,
        blob_hash: &str,
        created_by: &str,
    ) -> Result<SoundboardSoundRow, SoundboardError> {
        let name = validate_sound_name(name)?;
        let emoji = validate_sound_emoji(emoji)?;
        let hash = BlobHash::parse(blob_hash)
            .map_err(|e| SoundboardError::InvalidArgument(format!("invalid blob hash: {e}")))?;

        let Some(size_bytes) = blobs.claim(&hash).await? else {
            return Err(SoundboardError::NotUploaded);
        };
        if size_bytes > MAX_SOUNDBOARD_FILE_BYTES {
            return Err(SoundboardError::InvalidArgument(format!(
                "audio clip is too large ({size_bytes} bytes; max {MAX_SOUNDBOARD_FILE_BYTES} bytes)"
            )));
        }

        let path = blobs.path(&hash);
        let duration_ms = match tokio::task::spawn_blocking(move || inspect_audio_clip(&path)).await
        {
            Ok(Ok(ms)) => ms,
            Ok(Err(msg)) => return Err(SoundboardError::InvalidArgument(msg)),
            Err(e) => {
                error!(%hash, error = %e, "audio clip inspection panicked");
                return Err(SoundboardError::Internal("audio inspection failed".into()));
            }
        };

        let _change = self.changes.lock().await;
        if self.db.count_soundboard_sounds().await? >= MAX_SOUNDBOARD_SOUNDS {
            return Err(SoundboardError::LimitReached);
        }
        // Re-touch the blob right before referencing it in SQLite so the sweeper cannot race it.
        if blobs.claim(&hash).await?.is_none() {
            return Err(SoundboardError::NotUploaded);
        }
        let row = self
            .db
            .create_soundboard_sound(name, emoji, &hash.to_string(), duration_ms, created_by)
            .await?;
        self.publish().await;
        Ok(row)
    }

    /// Renames `sound_id` to `name` (trimmed) if `requester_id` created it or holds
    /// [`Role::Admin`] / [`Role::Owner`], and publishes the updated soundboard list.
    pub async fn rename(
        &self,
        sound_id: &str,
        name: &str,
        requester_id: &str,
        requester_role: Role,
    ) -> Result<SoundboardSoundRow, SoundboardError> {
        let name = validate_sound_name(name)?;
        let _change = self.changes.lock().await;
        self.check_can_manage(sound_id, requester_id, requester_role)
            .await?;
        let renamed = self
            .db
            .rename_soundboard_sound(sound_id, name)
            .await?
            .ok_or(SoundboardError::NotFound)?;
        self.publish().await;
        Ok(renamed)
    }

    /// Sets the emoji of `sound_id` to `emoji` (trimmed; empty removes it) if `requester_id`
    /// created it or holds [`Role::Admin`] / [`Role::Owner`], and publishes the updated
    /// soundboard list.
    pub async fn set_emoji(
        &self,
        sound_id: &str,
        emoji: &str,
        requester_id: &str,
        requester_role: Role,
    ) -> Result<SoundboardSoundRow, SoundboardError> {
        let emoji = validate_sound_emoji(emoji)?;
        let _change = self.changes.lock().await;
        self.check_can_manage(sound_id, requester_id, requester_role)
            .await?;
        let updated = self
            .db
            .set_soundboard_sound_emoji(sound_id, emoji)
            .await?
            .ok_or(SoundboardError::NotFound)?;
        self.publish().await;
        Ok(updated)
    }

    /// Deletes `sound_id` if `requester_id` created it or holds [`Role::Admin`] / [`Role::Owner`],
    /// and publishes the updated soundboard list.
    pub async fn delete(
        &self,
        sound_id: &str,
        requester_id: &str,
        requester_role: Role,
    ) -> Result<SoundboardSoundRow, SoundboardError> {
        let _change = self.changes.lock().await;
        self.check_can_manage(sound_id, requester_id, requester_role)
            .await?;
        let deleted = self
            .db
            .delete_soundboard_sound(sound_id)
            .await?
            .ok_or(SoundboardError::NotFound)?;
        self.publish().await;
        Ok(deleted)
    }

    /// Checks that `sound_id` exists and that `requester_id` created it or holds
    /// [`Role::Admin`] / [`Role::Owner`], who alone may rename or delete it.
    async fn check_can_manage(
        &self,
        sound_id: &str,
        requester_id: &str,
        requester_role: Role,
    ) -> Result<(), SoundboardError> {
        let existing = self
            .db
            .find_soundboard_sound(sound_id)
            .await?
            .ok_or(SoundboardError::NotFound)?;
        let allowed = matches!(requester_role, Role::Admin | Role::Owner)
            || existing.created_by.as_deref() == Some(requester_id);
        if allowed {
            Ok(())
        } else {
            Err(SoundboardError::Forbidden)
        }
    }

    async fn publish(&self) {
        match self.db.list_soundboard_sounds().await {
            Ok(sounds) => {
                self.updates
                    .send_replace(sounds.iter().map(SoundboardSoundRow::to_wire).collect());
            }
            Err(e) => {
                warn!(error = %e, "failed to list soundboard sounds after change; not pushed")
            }
        }
    }
}

/// Trims `name` and checks it is 1..=[`MAX_SOUNDBOARD_NAME_CHARS`] non-control characters.
pub fn validate_sound_name(name: &str) -> Result<&str, SoundboardError> {
    let trimmed = name.trim();
    if !is_valid_soundboard_name(trimmed) {
        return Err(SoundboardError::InvalidArgument(format!(
            "sound name must be 1..={MAX_SOUNDBOARD_NAME_CHARS} printable characters"
        )));
    }
    Ok(trimmed)
}

/// Trims `emoji` and checks it is empty or 1..=[`MAX_SOUNDBOARD_EMOJI_CHARS`] characters without
/// spaces or control characters.
pub fn validate_sound_emoji(emoji: &str) -> Result<&str, SoundboardError> {
    let trimmed = emoji.trim();
    if !is_valid_soundboard_emoji(trimmed) {
        return Err(SoundboardError::InvalidArgument(format!(
            "sound emoji must be empty or 1..={MAX_SOUNDBOARD_EMOJI_CHARS} characters without spaces"
        )));
    }
    Ok(trimmed)
}

/// Decodes an uploaded audio file with `symphonia` to verify that it is a valid MP3, WAV,
/// OGG/Vorbis, or FLAC clip whose duration is `1..=MAX_SOUNDBOARD_DURATION_MS` ms.
pub fn inspect_audio_clip(path: &Path) -> Result<u32, String> {
    let file = File::open(path).map_err(|e| format!("failed to open audio blob: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut format = symphonia::default::get_probe()
        .probe(
            &Hint::new(),
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("unsupported audio format: {e}"))?;

    let track = format
        .default_track(TrackType::Audio)
        .filter(|t| t.codec_params.as_ref().is_some_and(|p| p.is_audio()))
        .or_else(|| {
            format
                .tracks()
                .iter()
                .find(|t| t.codec_params.as_ref().is_some_and(|p| p.is_audio()))
        })
        .ok_or_else(|| "file contains no supported audio track".to_string())?;

    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| "file contains no supported audio track".to_string())?
        .clone();
    if let Some(rate) = audio_params.sample_rate
        && !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&rate)
    {
        return Err(format!("unsupported sample rate: {rate} Hz"));
    }

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|e| format!("unsupported audio codec: {e}"))?;

    let mut sample_rate = audio_params.sample_rate;
    let mut total_frames: u64 = 0;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => return Err(format!("failed to read audio packet: {e}")),
        };

        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => return Err(format!("failed to decode audio: {e}")),
        };

        let rate = match sample_rate {
            Some(r) => r,
            None => {
                let r = decoded.spec().rate();
                if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&r) {
                    return Err(format!("unsupported sample rate: {r} Hz"));
                }
                sample_rate = Some(r);
                r
            }
        };

        total_frames = total_frames.saturating_add(decoded.frames() as u64);
        let elapsed_ms = total_frames.saturating_mul(1_000) / u64::from(rate);
        if elapsed_ms > u64::from(MAX_SOUNDBOARD_DURATION_MS) {
            return Err(format!(
                "audio clip is too long (max {} seconds)",
                MAX_SOUNDBOARD_DURATION_MS / 1_000
            ));
        }
    }

    let Some(rate) = sample_rate else {
        return Err("audio file contains no audio samples".into());
    };
    if total_frames == 0 {
        return Err("audio file contains no audio samples".into());
    }

    let duration_ms = ((total_frames.saturating_mul(1_000) / u64::from(rate)) as u32)
        .clamp(1, MAX_SOUNDBOARD_DURATION_MS);
    Ok(duration_ms)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use entmoot_proto::wire::ChannelKind;

    use super::*;
    use crate::blobs::BlobLimits;

    fn make_wav_bytes(sample_rate: u32, frames: usize) -> Vec<u8> {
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

    #[tokio::test]
    async fn create_validates_audio_and_enforces_delete_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("entmoot.db"))
            .await
            .unwrap();
        let blobs = BlobStore::open(
            &dir.path().join("blobs"),
            BlobLimits {
                max_file_bytes: 16 * 1024 * 1024,
                quota_bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap();

        let owner_inv = db.create_invite(Role::Owner, None, 1, 0).await.unwrap();
        let member_inv = db.create_invite(Role::Member, None, 2, 0).await.unwrap();
        let owner = db
            .register_user_with_invite(&[1u8; 32], "Owner", &owner_inv.code)
            .await
            .unwrap()
            .unwrap();
        let alice = db
            .register_user_with_invite(&[2u8; 32], "Alice", &member_inv.code)
            .await
            .unwrap()
            .unwrap();
        let bob = db
            .register_user_with_invite(&[3u8; 32], "Bob", &member_inv.code)
            .await
            .unwrap()
            .unwrap();
        let _ = db
            .create_channel("Lounge", ChannelKind::ChannelVoice, 256)
            .await
            .unwrap();

        let directory = SoundboardDirectory::new(db.clone());
        let mut rx = directory.subscribe();

        // Reject non-audio blob.
        let bad_hash = blobs
            .store_bytes(b"definitely not audio")
            .await
            .unwrap()
            .unwrap()
            .to_string();
        assert!(matches!(
            directory
                .create(&blobs, "Oops", "", &bad_hash, &alice.id)
                .await,
            Err(SoundboardError::InvalidArgument(_))
        ));

        // Reject >10s WAV.
        let long_wav = make_wav_bytes(8_000, 88_000);
        let long_hash = blobs
            .store_bytes(&long_wav)
            .await
            .unwrap()
            .unwrap()
            .to_string();
        assert!(matches!(
            directory
                .create(&blobs, "Too Long", "", &long_hash, &alice.id)
                .await,
            Err(SoundboardError::InvalidArgument(_))
        ));

        // Accept valid 0.5s WAV.
        let wav = make_wav_bytes(48_000, 24_000);
        let wav_hash = blobs.store_bytes(&wav).await.unwrap().unwrap().to_string();
        let sound = directory
            .create(&blobs, "  Airhorn  ", " 📢 ", &wav_hash, &alice.id)
            .await
            .unwrap();
        assert_eq!(sound.name, "Airhorn");
        assert_eq!(sound.emoji, "📢");
        assert_eq!(sound.duration_ms, 500);
        assert_eq!(rx.borrow_and_update().len(), 1);
        assert!(
            db.referenced_blob_hashes()
                .await
                .unwrap()
                .contains(&wav_hash)
        );

        // Bob (another regular Member) cannot delete Alice's sound.
        assert!(matches!(
            directory.delete(&sound.id, &bob.id, Role::Member).await,
            Err(SoundboardError::Forbidden)
        ));

        // Bob cannot rename it either, and a blank name is refused.
        assert!(matches!(
            directory
                .rename(&sound.id, "Bob's", &bob.id, Role::Member)
                .await,
            Err(SoundboardError::Forbidden)
        ));
        assert!(matches!(
            directory
                .rename(&sound.id, "   ", &alice.id, Role::Member)
                .await,
            Err(SoundboardError::InvalidArgument(_))
        ));

        // Alice can rename her own sound; the name is trimmed and the new list published.
        let renamed = directory
            .rename(&sound.id, "  Foghorn ", &alice.id, Role::Member)
            .await
            .unwrap();
        assert_eq!(renamed.name, "Foghorn");
        assert_eq!(renamed.blob_hash, sound.blob_hash);
        assert_eq!(rx.borrow_and_update()[0].name, "Foghorn");
        assert_eq!(renamed.emoji, "📢", "renaming keeps the emoji");

        // Only Alice (or an Admin/Owner) changes its emoji, to a valid one or none.
        assert!(matches!(
            directory
                .set_emoji(&sound.id, "🦆", &bob.id, Role::Member)
                .await,
            Err(SoundboardError::Forbidden)
        ));
        assert!(matches!(
            directory
                .set_emoji(&sound.id, "🦆 🦆", &alice.id, Role::Member)
                .await,
            Err(SoundboardError::InvalidArgument(_))
        ));
        let ducked = directory
            .set_emoji(&sound.id, "🦆", &alice.id, Role::Member)
            .await
            .unwrap();
        assert_eq!(ducked.emoji, "🦆");
        assert_eq!(ducked.name, "Foghorn");
        assert_eq!(rx.borrow_and_update()[0].emoji, "🦆");
        let cleared = directory
            .set_emoji(&sound.id, " ", &owner.id, Role::Owner)
            .await
            .unwrap();
        assert_eq!(cleared.emoji, "");
        assert_eq!(rx.borrow_and_update()[0].emoji, "");

        // Alice can delete her own sound.
        directory
            .delete(&sound.id, &alice.id, Role::Member)
            .await
            .unwrap();
        assert!(rx.borrow_and_update().is_empty());

        // Owner can delete Alice's sound.
        let sound2 = directory
            .create(&blobs, "Drumroll", "", &wav_hash, &alice.id)
            .await
            .unwrap();
        directory
            .delete(&sound2.id, &owner.id, Role::Owner)
            .await
            .unwrap();
        assert!(rx.borrow_and_update().is_empty());
    }
}
