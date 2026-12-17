//! Soundboard clip uploads, disk/memory caching, and local playback: for voice rooms, and
//! previews only we hear.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use entmoot_audio::decode_audio_clip;
use entmoot_proto::blob::BlobHash;
use entmoot_proto::{
    MAX_SOUNDBOARD_EMOJI_CHARS, MAX_SOUNDBOARD_FILE_BYTES, MAX_SOUNDBOARD_NAME_CHARS,
    is_valid_soundboard_emoji, is_valid_soundboard_name,
};
use tracing::{debug, info, warn};

use crate::blobs::{BlobTransport, download_file};

use super::connection::Slot;
use super::{ActorState, ClientUpdate};

/// Maximum number of decoded stereo 48 kHz soundboard clips kept hot in RAM.
const MAX_CACHED_CLIPS: usize = 32;

/// Why a soundboard clip is played, which decides whether it still plays once it has loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClipPlayback {
    /// Someone played it in our voice call: heard while we are in one, undeafened, with the
    /// soundboard unmuted.
    Call,
    /// We preview it, alone: heard whatever the call and the soundboard's mute.
    Preview,
}

/// Clips still playing, by id, with when each ends, so a clip played again before it ends
/// does not start over itself.
#[derive(Debug, Default)]
pub(super) struct PlayingClips(HashMap<String, Instant>);

impl PlayingClips {
    /// Starts clip `sound_id`, `duration` long, at `now`, unless it is still playing.
    /// Returns whether it started.
    fn start(&mut self, sound_id: &str, duration: Duration, now: Instant) -> bool {
        self.0.retain(|_, ends| *ends > now);
        if self.0.contains_key(sound_id) {
            return false;
        }
        self.0.insert(sound_id.to_owned(), now + duration);
        true
    }
}

/// Results sent back into the actor loop from background soundboard decode/transfer tasks.
pub(super) enum SoundboardEvent {
    /// A clip blob was loaded (from disk cache or server) and decoded to 48 kHz stereo PCM.
    ClipReady {
        blob_hash: String,
        result: Result<Arc<[f32]>, String>,
        playback: ClipPlayback,
    },
    /// A local audio file was validated, decoded, and uploaded as a blob, ready to register via RPC.
    UploadPrepared {
        host: String,
        port: u16,
        name: String,
        emoji: String,
        result: Result<(BlobHash, Arc<[f32]>), String>,
    },
}

impl ActorState {
    pub(super) async fn set_soundboard_volume(&mut self, volume: f32) {
        self.config.soundboard_volume = volume.clamp(0.0, 1.0);
        if self.config.soundboard_volume <= 0.001 {
            self.sound_player.stop_soundboard();
        }
        if let Err(e) = self.save_config().await {
            warn!(error = %e, "failed to persist client config");
        }
        debug!(
            volume = self.config.soundboard_volume,
            "saved soundboard volume"
        );
    }

    pub(super) async fn set_soundboard_muted(&mut self, muted: bool) {
        self.config.soundboard_muted = muted;
        if muted {
            self.sound_player.stop_soundboard();
        }
        if let Err(e) = self.save_config().await {
            warn!(error = %e, "failed to persist client config");
        }
        info!(muted, "saved soundboard mute setting");
    }

    pub(super) async fn create_soundboard_sound(
        &mut self,
        name: String,
        emoji: String,
        path: PathBuf,
    ) {
        let trimmed = name.trim().to_string();
        let emoji = emoji.trim().to_string();
        let invalid = if !is_valid_soundboard_name(&trimmed) {
            Some(format!(
                "Sound name must be 1..={MAX_SOUNDBOARD_NAME_CHARS} printable characters."
            ))
        } else if !is_valid_soundboard_emoji(&emoji) {
            Some(invalid_emoji_message())
        } else {
            None
        };
        if let Some(msg) = invalid {
            self.update_tx
                .emit(ClientUpdate::SoundboardUploadFinished {
                    result: Err(msg.clone()),
                })
                .await;
            self.update_tx.emit(ClientUpdate::Error(msg)).await;
            return;
        }
        let Some(conn) = self.servers.viewed.as_ref() else {
            let msg = "Connect to a server before adding soundboard clips.".to_string();
            self.update_tx
                .emit(ClientUpdate::SoundboardUploadFinished {
                    result: Err(msg.clone()),
                })
                .await;
            self.update_tx.emit(ClientUpdate::Error(msg)).await;
            return;
        };

        let host = conn.host.clone();
        let port = conn.port;
        let transport = conn.session.blob_transport();
        let cache_dir = conn.soundboard_cache_dir.clone();
        let tx = self.channels.soundboard_tx.clone();

        tokio::spawn(async move {
            let result = prepare_and_upload_clip(&transport, &cache_dir, &path).await;
            let _ = tx
                .send(SoundboardEvent::UploadPrepared {
                    host,
                    port,
                    name: trimmed,
                    emoji,
                    result,
                })
                .await;
        });
    }

    pub(super) async fn rename_soundboard_sound(&mut self, sound_id: String, name: String) {
        let trimmed = name.trim();
        if !is_valid_soundboard_name(trimmed) {
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Sound name must be 1..={MAX_SOUNDBOARD_NAME_CHARS} printable characters."
                )))
                .await;
            return;
        }
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn
            .session
            .rename_soundboard_sound(&sound_id, trimmed)
            .await
        {
            Ok(info) => info!(%sound_id, name = %info.name, "renamed soundboard clip"),
            Err(e) => {
                warn!(%sound_id, error = %e, "failed to rename soundboard sound");
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "Rename soundboard clip failed: {e}"
                    )))
                    .await;
            }
        }
    }

    pub(super) async fn set_soundboard_sound_emoji(&mut self, sound_id: String, emoji: String) {
        let emoji = emoji.trim();
        if !is_valid_soundboard_emoji(emoji) {
            self.update_tx
                .emit(ClientUpdate::Error(invalid_emoji_message()))
                .await;
            return;
        }
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn
            .session
            .set_soundboard_sound_emoji(&sound_id, emoji)
            .await
        {
            Ok(info) => info!(%sound_id, emoji = %info.emoji, "set soundboard clip emoji"),
            Err(e) => {
                warn!(%sound_id, error = %e, "failed to set soundboard sound emoji");
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "Changing the soundboard clip's icon failed: {e}"
                    )))
                    .await;
            }
        }
    }

    pub(super) async fn delete_soundboard_sound(&mut self, sound_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.delete_soundboard_sound(&sound_id).await {
            warn!(%sound_id, error = %e, "failed to delete soundboard sound");
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Delete soundboard clip failed: {e}"
                )))
                .await;
        }
    }

    pub(super) async fn play_soundboard_sound(&mut self, sound_id: String) {
        // Prefer the active voice server if it owns this clip; otherwise ask the viewed server so
        // it can return the authoritative precondition error.
        let conn = if self
            .servers
            .voice_server()
            .is_some_and(|c| c.soundboard_sounds.iter().any(|s| s.id == sound_id))
        {
            self.servers.voice_server_mut()
        } else {
            self.servers.viewed.as_mut()
        };
        let Some(conn) = conn else {
            return;
        };
        if let Err(e) = conn.session.play_soundboard_sound(&sound_id).await {
            warn!(%sound_id, error = %e, "failed to play soundboard sound");
            self.update_tx
                .emit(ClientUpdate::Error(format!("Soundboard play failed: {e}")))
                .await;
        }
    }

    /// Plays clip `sound_id`, played in our call on the server in `slot`, unless it is still
    /// playing there: every client drops the same repeat, so no one hears it over itself.
    pub(super) async fn handle_soundboard_played(
        &mut self,
        slot: Slot,
        sound_id: String,
        triggered_by_user_id: String,
    ) {
        let clip = self.find_clip(slot, &sound_id);
        if let Some((_, duration)) = &clip
            && !self
                .soundboard_call_clips
                .start(&sound_id, *duration, Instant::now())
        {
            debug!(%sound_id, "dropped soundboard play of a clip still playing in the call");
            return;
        }
        self.update_tx
            .emit(ClientUpdate::SoundboardPlayed {
                sound_id: sound_id.clone(),
                triggered_by_user_id,
            })
            .await;

        if !self.call_hears_soundboard() {
            return;
        }
        let Some((blob_hash, _)) = clip else {
            debug!(%sound_id, "soundboard clip not found in local soundboard list");
            return;
        };
        self.play_clip(slot, blob_hash, ClipPlayback::Call);
    }

    /// Plays clip `sound_id` of the viewed server to us alone, loading it first if needed,
    /// unless its last preview is still playing.
    pub(super) fn preview_soundboard_sound(&mut self, sound_id: &str) {
        let Some((blob_hash, duration)) = self.find_clip(Slot::Viewed, sound_id) else {
            debug!(%sound_id, "soundboard clip to preview not found");
            return;
        };
        if !self
            .soundboard_previews
            .start(sound_id, duration, Instant::now())
        {
            debug!(%sound_id, "soundboard clip is still previewing");
            return;
        }
        debug!(%sound_id, "previewing soundboard clip");
        self.play_clip(Slot::Viewed, blob_hash, ClipPlayback::Preview);
    }

    /// Whether clips played in our voice call are heard: not while deafened, with the
    /// soundboard muted, or at no volume.
    fn call_hears_soundboard(&self) -> bool {
        !self.self_deafened
            && !self.config.soundboard_muted
            && self.config.soundboard_volume > 0.001
    }

    /// The blob and length of clip `sound_id` on the server in `slot`.
    fn find_clip(&mut self, slot: Slot, sound_id: &str) -> Option<(String, Duration)> {
        self.servers
            .get_mut(slot)?
            .soundboard_sounds
            .iter()
            .find(|s| s.id == sound_id)
            .map(|s| {
                (
                    s.blob_hash.clone(),
                    Duration::from_millis(u64::from(s.duration_ms)),
                )
            })
    }

    /// Plays clip `blob_hash` of the server in `slot` for `playback`: at once if it is in
    /// memory, else once it has been read from disk or downloaded, and decoded.
    fn play_clip(&mut self, slot: Slot, blob_hash: String, playback: ClipPlayback) {
        if let Some(samples) = self.soundboard_pcm_cache.get(&blob_hash) {
            self.sound_player
                .play_soundboard(Arc::clone(samples), self.config.soundboard_volume);
            return;
        }
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        // Already loading: it plays once, for whichever asked first.
        if !self.soundboard_loading.insert(blob_hash.clone()) {
            return;
        }
        let transport = conn.session.blob_transport();
        let cache_dir = conn.soundboard_cache_dir.clone();
        let tx = self.channels.soundboard_tx.clone();
        tokio::spawn(async move {
            let result = load_or_download_clip(&transport, &cache_dir, &blob_hash).await;
            let _ = tx
                .send(SoundboardEvent::ClipReady {
                    blob_hash,
                    result,
                    playback,
                })
                .await;
        });
    }

    pub(super) async fn handle_soundboard_event(&mut self, event: SoundboardEvent) {
        match event {
            SoundboardEvent::ClipReady {
                blob_hash,
                result,
                playback,
            } => {
                self.soundboard_loading.remove(&blob_hash);
                match result {
                    Ok(samples) => {
                        self.insert_soundboard_cache(blob_hash, Arc::clone(&samples));
                        // The call may have ended, or the soundboard been muted, meanwhile.
                        let play = match playback {
                            ClipPlayback::Call => {
                                self.servers.voice().is_some() && self.call_hears_soundboard()
                            }
                            ClipPlayback::Preview => true,
                        };
                        if play {
                            self.sound_player
                                .play_soundboard(samples, self.config.soundboard_volume);
                        }
                    }
                    Err(err) => {
                        warn!(%blob_hash, error = %err, "failed to load soundboard clip");
                    }
                }
            }
            SoundboardEvent::UploadPrepared {
                host,
                port,
                name,
                emoji,
                result,
            } => {
                let (hash, samples) = match result {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(%name, error = %err, "soundboard clip upload failed");
                        self.update_tx
                            .emit(ClientUpdate::SoundboardUploadFinished {
                                result: Err(err.clone()),
                            })
                            .await;
                        self.update_tx.emit(ClientUpdate::Error(err)).await;
                        return;
                    }
                };
                let Some(conn) = self
                    .servers
                    .viewed
                    .as_mut()
                    .filter(|c| c.host == host && c.port == port)
                else {
                    let msg = "Disconnected before soundboard upload finished.".to_string();
                    self.update_tx
                        .emit(ClientUpdate::SoundboardUploadFinished { result: Err(msg) })
                        .await;
                    return;
                };
                match conn
                    .session
                    .create_soundboard_sound(&name, emoji, hash)
                    .await
                {
                    Ok(info) => {
                        info!(sound_id = %info.id, name = %info.name, "added soundboard clip");
                        self.insert_soundboard_cache(info.blob_hash.clone(), samples);
                        self.update_tx
                            .emit(ClientUpdate::SoundboardUploadFinished { result: Ok(info) })
                            .await;
                    }
                    Err(e) => {
                        let msg = format!("Could not add soundboard clip: {e}");
                        warn!(%name, error = %e, "server rejected soundboard clip");
                        self.update_tx
                            .emit(ClientUpdate::SoundboardUploadFinished {
                                result: Err(msg.clone()),
                            })
                            .await;
                        self.update_tx.emit(ClientUpdate::Error(msg)).await;
                    }
                }
            }
        }
    }

    fn insert_soundboard_cache(&mut self, blob_hash: String, samples: Arc<[f32]>) {
        if self.soundboard_pcm_cache.len() >= MAX_CACHED_CLIPS
            && !self.soundboard_pcm_cache.contains_key(&blob_hash)
            && let Some(evict_key) = self.soundboard_pcm_cache.keys().next().cloned()
        {
            self.soundboard_pcm_cache.remove(&evict_key);
        }
        self.soundboard_pcm_cache.insert(blob_hash, samples);
    }
}

/// Says what makes a soundboard clip's emoji valid.
fn invalid_emoji_message() -> String {
    format!(
        "A clip's icon must be one emoji (at most {MAX_SOUNDBOARD_EMOJI_CHARS} characters, no \
         spaces)."
    )
}

async fn prepare_and_upload_clip(
    transport: &BlobTransport,
    cache_dir: &Path,
    path: &Path,
) -> Result<(BlobHash, Arc<[f32]>), String> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("Could not read audio file: {e}"))?;
    if meta.len() > MAX_SOUNDBOARD_FILE_BYTES {
        return Err(format!(
            "Audio file is too large (max {} MiB).",
            MAX_SOUNDBOARD_FILE_BYTES / (1024 * 1024)
        ));
    }

    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| format!("Could not read audio file: {e}"))?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_string);

    let bytes_for_decode = bytes.clone();
    let (hash, decoded) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let decoded = decode_audio_clip(&bytes_for_decode, ext.as_deref())
            .map_err(|e| format!("Invalid audio clip: {e}"))?;
        let hash = BlobHash::from_bytes(*blake3::hash(&bytes_for_decode).as_bytes());
        Ok((hash, decoded))
    })
    .await
    .map_err(|e| format!("Audio decoding failed: {e}"))??;

    let size = bytes.len() as u64;
    transport
        .upload(hash, size, Cursor::new(bytes.clone()), |_| {})
        .await
        .map_err(|e| format!("Audio upload failed: {e}"))?;

    // Best-effort local disk cache so playback stays instant across restarts.
    if tokio::fs::create_dir_all(cache_dir).await.is_ok() {
        let dest = cache_dir.join(hash.to_string());
        let _ = tokio::fs::write(&dest, &bytes).await;
    }

    Ok((hash, decoded.samples))
}

async fn load_or_download_clip(
    transport: &BlobTransport,
    cache_dir: &Path,
    blob_hash: &str,
) -> Result<Arc<[f32]>, String> {
    let hash = BlobHash::parse(blob_hash).map_err(|e| format!("Invalid blob hash: {e}"))?;
    let cached_path = cache_dir.join(hash.to_string());

    if let Ok(bytes) = tokio::fs::read(&cached_path).await {
        let cached = tokio::task::spawn_blocking(move || {
            if BlobHash::from_bytes(*blake3::hash(&bytes).as_bytes()) != hash {
                return Ok(None);
            }
            decode_audio_clip(&bytes, None)
                .map(|clip| Some(clip.samples))
                .map_err(|e| format!("Failed to decode soundboard clip: {e}"))
        })
        .await
        .map_err(|e| format!("Soundboard decode task failed: {e}"))??;
        if let Some(samples) = cached {
            return Ok(samples);
        }
    }

    tokio::fs::create_dir_all(cache_dir)
        .await
        .map_err(|e| format!("Could not create soundboard cache directory: {e}"))?;
    download_file(transport, hash, &cached_path, |_| {})
        .await
        .map_err(|e| format!("Failed to download soundboard clip: {e}"))?;
    let bytes = tokio::fs::read(&cached_path)
        .await
        .map_err(|e| format!("Failed to read downloaded soundboard clip: {e}"))?;

    tokio::task::spawn_blocking(move || {
        decode_audio_clip(&bytes, None)
            .map(|clip| clip.samples)
            .map_err(|e| format!("Failed to decode soundboard clip: {e}"))
    })
    .await
    .map_err(|e| format!("Soundboard decode task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_does_not_start_again_until_it_has_ended() {
        let mut playing = PlayingClips::default();
        let start = Instant::now();
        let length = Duration::from_millis(2_400);

        assert!(playing.start("airhorn", length, start));
        assert!(!playing.start("airhorn", length, start + Duration::from_millis(300)));
        assert!(!playing.start("airhorn", length, start + Duration::from_millis(2_399)));
        assert!(
            playing.start("drumroll", length, start + Duration::from_millis(300)),
            "other clips still play alongside it"
        );
        assert!(playing.start("airhorn", length, start + length));
    }
}
