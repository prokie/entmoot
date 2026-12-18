//! Persistent client configuration, saved server bookmarks, and local Ed25519 key storage.

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use directories::ProjectDirs;
use entmoot_audio::{InputMode, VoiceDspConfig};
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::{InviteUri, InviteUriError};
use serde::de::{self, IgnoredAny, SeqAccess, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::identity::{ClientIdentity, IdentityError};
use crate::ptt::PttKey;
use crate::video::StreamQuality;

/// Errors produced when loading or saving client profiles or identity keys.
#[derive(Debug, Error)]
pub enum StorageError {
    /// Filesystem I/O failure.
    #[error("storage I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// TOML config deserialization error.
    #[error("config parse error: {0}")]
    TomlDe(#[from] toml::de::Error),
    /// TOML config serialization error.
    #[error("config serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    /// Ed25519 identity load or generation failure.
    #[error("identity error: {0}")]
    Identity(#[from] IdentityError),
}

/// Bookmarked self-hosted Entmoot server saved after first successful TOFU/WebPKI connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    /// Server display name advertised during handshake.
    pub name: String,
    /// Hostname or IP literal.
    pub host: String,
    /// QUIC UDP port.
    pub port: u16,
    /// Pinned SHA-256 leaf TLS fingerprint (`None` for WebPKI CA-signed domains).
    ///
    /// Accepts both the current URL-safe base64 string and the legacy 32-integer array format.
    #[serde(default, deserialize_with = "deserialize_legacy_fingerprint")]
    pub fingerprint: Option<CertFingerprint>,
    /// BLAKE3 hash of the server's avatar blob, if it has one (used to load its cached icon
    /// before reconnecting).
    #[serde(default)]
    pub avatar_hash: Option<String>,
}

impl SavedServer {
    /// Builds an invite-free [`InviteUri`] for reconnecting with this client's Ed25519 identity.
    pub fn to_reconnect_uri(&self) -> Result<InviteUri, InviteUriError> {
        InviteUri::try_new(self.host.clone(), self.port, self.fingerprint, None)
    }
}

fn deserialize_legacy_fingerprint<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CertFingerprint>, D::Error> {
    struct LegacyFingerprintVisitor;

    impl<'de> Visitor<'de> for LegacyFingerprintVisitor {
        type Value = Option<CertFingerprint>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a URL-safe base64 SHA-256 fingerprint or a 32-byte array")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            deserializer.deserialize_any(self)
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            CertFingerprint::from_base64_url(v)
                .map(Some)
                .map_err(|_| E::invalid_value(Unexpected::Str(v), &self))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut bytes = [0u8; CertFingerprint::LEN];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(i, &self))?;
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::invalid_length(CertFingerprint::LEN + 1, &self));
            }
            Ok(Some(CertFingerprint::from_bytes(bytes)))
        }
    }

    deserializer.deserialize_any(LegacyFingerprintVisitor)
}

/// Persisted user selection for microphone transmission gating mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SavedInputMode {
    /// Voice Activity Detection noise gate using `vad_threshold_dbfs`.
    #[default]
    VoiceActivity,
    /// Transmit only while holding the configured Push-to-Talk trigger.
    PushToTalk,
    /// Continuous open microphone (Opus DTX still compresses pure silence).
    OpenMic,
}

/// Persistent user preferences and saved Entmoot server list (`config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    /// Default display name sent when authenticating to servers.
    pub display_name: String,
    /// Target Opus voice bitrate in kbps (`16..=510`, default `192`).
    pub audio_bitrate_kbps: u32,
    /// Encode microphone voice in stereo (true) or mono (false).
    pub stereo_voice: bool,
    /// Selected OS input device ID (`None` = system default microphone).
    pub capture_device_id: Option<String>,
    /// Selected OS output device ID (`None` = system default speakers/headset).
    pub playback_device_id: Option<String>,
    /// Selected OS webcam device ID (`None` = system default camera).
    pub webcam_device_id: Option<String>,
    /// XDG Desktop Portal restore token for the screen or window last shared on Linux, so the
    /// next share reuses it without the portal's source picker. The portal hands out a new token
    /// with every share, and each token works once.
    pub screen_share_restore_token: Option<String>,
    /// Resolution, framerate and bitrate for screen shares.
    pub screen_share_quality: StreamQuality,
    /// Resolution, framerate and bitrate for the camera.
    pub webcam_quality: StreamQuality,
    /// Show each stream's format, encoder, frame rates, bitrate and timings in the UI. Off by
    /// default for a cleaner view.
    pub show_stream_info: bool,
    /// Show voice diagnostics (packet counts, xruns, AEC ERLE, RTT, uplink/downlink loss,
    /// throughput, and per-track codec, bitrate and jitter) in the voice stage. Off by default for
    /// a cleaner view.
    pub show_audio_info: bool,
    /// Look for a new release at startup and every 12 hours.
    pub check_for_updates: bool,
    /// Play local notification sounds for voice call and chat events.
    pub sounds_enabled: bool,
    /// Linear playback volume for notification sounds (`0.0..=1.0`, default `0.75`).
    pub sound_volume: f32,
    /// Linear playback volume for server soundboard clips (`0.0..=1.0`, default `0.75`).
    pub soundboard_volume: f32,
    /// Locally mute all server soundboard playback without muting voice or notification cues.
    pub soundboard_muted: bool,
    /// Selected microphone gating mode (`VoiceActivity`, `PushToTalk`, or `OpenMic`).
    pub input_mode: SavedInputMode,
    /// VAD gate open threshold in dBFS (`-65.0..=-10.0`, default `-40.0`).
    pub vad_threshold_dbfs: f32,
    /// Preferred Push-to-Talk hotkey preset.
    pub ptt_key: PttKey,
    /// Sender voice DSP settings (HPF, AEC3 echo cancellation, noise suppression, AGC2).
    pub dsp: VoiceDspConfig,
    /// Previously joined servers for one-click reconnection.
    pub servers: Vec<SavedServer>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        let default_name = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s.chars().count() <= 32)
            .unwrap_or_else(|| "Ent".to_string());

        Self {
            display_name: default_name,
            audio_bitrate_kbps: 192,
            stereo_voice: true,
            capture_device_id: None,
            playback_device_id: None,
            webcam_device_id: None,
            screen_share_restore_token: None,
            screen_share_quality: StreamQuality::SCREEN_DEFAULT,
            webcam_quality: StreamQuality::WEBCAM_DEFAULT,
            show_stream_info: false,
            show_audio_info: false,
            check_for_updates: true,
            sounds_enabled: true,
            sound_volume: 0.75,
            soundboard_volume: 0.75,
            soundboard_muted: false,
            input_mode: SavedInputMode::default(),
            vad_threshold_dbfs: -40.0,
            ptt_key: PttKey::default(),
            dsp: VoiceDspConfig::default(),
            servers: Vec::new(),
        }
    }
}

impl ClientConfig {
    /// Builds the live [`InputMode`] corresponding to the persisted gating & VAD settings.
    pub fn effective_input_mode(&self) -> InputMode {
        match self.input_mode {
            SavedInputMode::VoiceActivity => {
                let open = self.vad_threshold_dbfs.clamp(-65.0, -10.0);
                InputMode::VoiceActivity {
                    open_threshold_dbfs: open,
                    close_threshold_dbfs: open - 6.0,
                    hold_frames: 24,
                }
            }
            SavedInputMode::PushToTalk => InputMode::PushToTalk {
                release_tail_frames: 4,
            },
            SavedInputMode::OpenMic => InputMode::OpenMic,
        }
    }

    /// Inserts or updates a saved server entry matched by `(host, port)`.
    pub fn upsert_server(&mut self, server: SavedServer) {
        if let Some(existing) = self
            .servers
            .iter_mut()
            .find(|s| s.host == server.host && s.port == server.port)
        {
            *existing = server;
        } else {
            self.servers.push(server);
        }
    }

    /// Updates the saved avatar hash for `(host, port)`, returning whether it changed.
    pub fn set_server_avatar(
        &mut self,
        host: &str,
        port: u16,
        avatar_hash: Option<String>,
    ) -> bool {
        let Some(server) = self
            .servers
            .iter_mut()
            .find(|s| s.host == host && s.port == port)
        else {
            return false;
        };
        if server.avatar_hash == avatar_hash {
            return false;
        }
        server.avatar_hash = avatar_hash;
        true
    }

    /// Removes the saved server at `(host, port)`, returning whether there was one.
    pub fn remove_server(&mut self, host: &str, port: u16) -> bool {
        let before = self.servers.len();
        self.servers.retain(|s| !(s.host == host && s.port == port));
        self.servers.len() != before
    }
}

/// Manages OS-standard config (`config.toml`) and private Ed25519 identity (`identity.pem`) paths.
#[derive(Debug, Clone)]
pub struct ClientProfileStore {
    config_dir: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
}

impl ClientProfileStore {
    /// Opens the standard OS profile directories (`~/.config/entmoot`, `~/.local/share/entmoot`
    /// and `~/.cache/entmoot` on Linux, `%APPDATA%/entmoot` and `%LOCALAPPDATA%/entmoot` on
    /// Windows), falling back to `./.entmoot` if unavailable.
    pub fn open_default() -> Self {
        if let Some(dirs) = ProjectDirs::from("dev", "entmoot", "entmoot") {
            Self {
                config_dir: dirs.config_dir().to_path_buf(),
                data_dir: dirs.data_dir().to_path_buf(),
                cache_dir: dirs.cache_dir().to_path_buf(),
            }
        } else {
            let fallback = PathBuf::from(".entmoot");
            Self {
                config_dir: fallback.clone(),
                cache_dir: fallback.join("cache"),
                data_dir: fallback,
            }
        }
    }

    /// Opens the named profile `name` inside the standard OS profile directories
    /// (`~/.config/entmoot/profiles/<name>` & `~/.local/share/entmoot/profiles/<name>` on Linux),
    /// so several identities can run side by side, e.g. for local testing, and survive reboots.
    ///
    /// Returns `None` if `name` is empty or has characters other than ASCII letters, digits, `-`
    /// and `_`.
    pub fn open_named(name: &str) -> Option<Self> {
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            return None;
        }
        let base = Self::open_default();
        Some(Self {
            config_dir: base.config_dir.join("profiles").join(name),
            data_dir: base.data_dir.join("profiles").join(name),
            cache_dir: base.cache_dir.join("profiles").join(name),
        })
    }

    /// Creates a store rooted at explicit directories (used for testing and portable installs),
    /// with its cache in `data_dir/cache`.
    pub fn open_at(config_dir: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            config_dir,
            cache_dir: data_dir.join("cache"),
            data_dir,
        }
    }

    /// Path to the persisted TOML client configuration file.
    pub fn config_path(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Directory for the app's log files.
    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Directory for downloaded images, which can be deleted at any time.
    pub fn image_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("images")
    }

    /// Directory for cached soundboard audio clips, which can be deleted at any time.
    pub fn soundboard_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("soundboard")
    }

    /// Directory for downloaded app updates, which can be deleted at any time.
    pub fn update_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("updates")
    }

    /// Path to our avatar, a PNG (see [`crate::avatar`]).
    pub fn avatar_path(&self) -> PathBuf {
        self.data_dir.join("avatar.png")
    }

    /// Path to the persisted PKCS#8 PEM Ed25519 private key file.
    pub fn identity_path(&self) -> PathBuf {
        self.data_dir.join("identity.pem")
    }

    /// Loads the client's Ed25519 identity or creates and persists a fresh keypair on first launch.
    pub fn load_or_create_identity(&self) -> Result<ClientIdentity, StorageError> {
        Ok(ClientIdentity::load_or_generate(&self.identity_path())?)
    }

    /// Loads `config.toml`, returning [`ClientConfig::default`] if not yet created.
    pub fn load_config(&self) -> Result<ClientConfig, StorageError> {
        let path = self.config_path();
        if !path.exists() {
            return Ok(ClientConfig::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(toml::from_str(&raw)?)
    }

    /// Renames a corrupt `config.toml` to `config.toml.corrupt` so a subsequent save does not
    /// silently overwrite the user's file.
    pub(crate) fn backup_corrupt_config(&self) -> std::io::Result<Option<PathBuf>> {
        let path = self.config_path();
        let backup = path.with_extension("toml.corrupt");
        match fs::rename(&path, &backup) {
            Ok(()) => Ok(Some(backup)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Persists `config` atomically into `config.toml`.
    pub fn save_config(&self, config: &ClientConfig) -> Result<(), StorageError> {
        static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

        fs::create_dir_all(&self.config_dir)?;
        let rendered = toml::to_string_pretty(config)?;
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp_path = self
            .config_dir
            .join(format!(".config.toml.{}.{seq}.tmp", std::process::id()));

        let result = (|| -> std::io::Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let mut file = opts.open(&temp_path)?;
            file.write_all(rendered.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp_path, self.config_path())?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn named_profiles_live_next_to_the_default_one() {
        let default = ClientProfileStore::open_default();
        let bob = ClientProfileStore::open_named("bob-2").unwrap();
        assert_eq!(
            bob.identity_path(),
            default.data_dir.join("profiles/bob-2/identity.pem")
        );
        assert_eq!(
            bob.config_path(),
            default.config_dir.join("profiles/bob-2/config.toml")
        );
        for bad in ["", "..", "a/b", "a\\b", "bob bob"] {
            assert!(
                ClientProfileStore::open_named(bad).is_none(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn backup_corrupt_config_moves_unreadable_file_aside() {
        let dir = tempdir().unwrap();
        let store = ClientProfileStore::open_at(dir.path().join("cfg"), dir.path().join("data"));
        assert_eq!(store.backup_corrupt_config().unwrap(), None);

        fs::create_dir_all(&store.config_dir).unwrap();
        fs::write(store.config_path(), "not = [valid toml").unwrap();
        assert!(store.load_config().is_err());

        let backup = store.backup_corrupt_config().unwrap().unwrap();
        assert_eq!(backup, store.config_dir.join("config.toml.corrupt"));
        assert!(!store.config_path().exists());
        assert_eq!(fs::read_to_string(&backup).unwrap(), "not = [valid toml");
    }

    #[test]
    fn config_roundtrip_and_server_upsert() {
        let dir = tempdir().unwrap();
        let store = ClientProfileStore::open_at(dir.path().join("cfg"), dir.path().join("data"));

        let mut cfg = store.load_config().unwrap();
        cfg.display_name = "Treebeard".into();
        let fp = CertFingerprint::from_bytes([9u8; 32]);
        cfg.upsert_server(SavedServer {
            name: "Fangorn".into(),
            host: "127.0.0.1".into(),
            port: 4433,
            fingerprint: Some(fp),
            avatar_hash: None,
        });
        cfg.upsert_server(SavedServer {
            name: "Fangorn Updated".into(),
            host: "127.0.0.1".into(),
            port: 4433,
            fingerprint: Some(fp),
            avatar_hash: None,
        });
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "Fangorn Updated");

        cfg.upsert_server(SavedServer {
            name: "Isengard".into(),
            host: "127.0.0.1".into(),
            port: 4434,
            fingerprint: None,
            avatar_hash: None,
        });
        assert!(cfg.remove_server("127.0.0.1", 4434));
        assert!(!cfg.remove_server("127.0.0.1", 4434));
        assert_eq!(cfg.servers.len(), 1);

        store.save_config(&cfg).unwrap();
        let reloaded = store.load_config().unwrap();
        assert_eq!(reloaded.display_name, "Treebeard");
        assert_eq!(reloaded.servers, cfg.servers);
    }

    #[test]
    fn stream_quality_loads_from_older_and_partial_configs() {
        // A config saved before stream quality settings existed gets the defaults.
        let old: ClientConfig = toml::from_str("display_name = \"Treebeard\"").unwrap();
        assert_eq!(old.screen_share_quality, StreamQuality::SCREEN_DEFAULT);
        assert_eq!(old.webcam_quality, StreamQuality::WEBCAM_DEFAULT);
        assert!(!old.show_stream_info, "stream information starts hidden");
        assert!(!old.show_audio_info, "audio information starts hidden");
        assert!(old.check_for_updates, "update checks start on");
        assert!(old.sounds_enabled, "notification sounds start on");
        assert!((old.sound_volume - 0.75).abs() < 1e-6);

        // A table missing some values still parses instead of resetting the whole config.
        let partial: ClientConfig =
            toml::from_str("display_name = \"Treebeard\"\n[webcam_quality]\nfps = 15\n").unwrap();
        assert_eq!(partial.display_name, "Treebeard");
        assert_eq!(partial.webcam_quality.fps, 15);

        let cfg = ClientConfig {
            screen_share_quality: StreamQuality {
                max_height: 1440,
                fps: 120,
                bitrate_kbps: 30_000,
            },
            ..ClientConfig::default()
        };
        let reloaded: ClientConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(reloaded.screen_share_quality, cfg.screen_share_quality);
    }

    #[test]
    fn configs_that_chose_deepfilternet_load_with_rnnoise() {
        let cfg: ClientConfig = toml::from_str(
            "display_name = \"Treebeard\"\n[dsp]\nnoise_suppression = \"DeepFilter\"\n",
        )
        .unwrap();
        assert_eq!(cfg.display_name, "Treebeard");
        assert_eq!(
            cfg.dsp.noise_suppression,
            entmoot_audio::NoiseSuppressionMode::Neural
        );
    }

    #[test]
    fn webpki_saved_server_preserves_none_fingerprint_across_roundtrip() {
        let dir = tempdir().unwrap();
        let store = ClientProfileStore::open_at(dir.path().join("cfg"), dir.path().join("data"));

        let mut cfg = ClientConfig::default();
        cfg.upsert_server(SavedServer {
            name: "CA Signed".into(),
            host: "chat.example.com".into(),
            port: 4433,
            fingerprint: None,
            avatar_hash: None,
        });
        store.save_config(&cfg).unwrap();

        let reloaded = store.load_config().unwrap();
        assert_eq!(reloaded.servers.len(), 1);
        assert_eq!(reloaded.servers[0].fingerprint, None);
        let reconnect_uri = reloaded.servers[0].to_reconnect_uri().unwrap();
        assert_eq!(reconnect_uri.fingerprint(), None);
        assert_eq!(reconnect_uri.host(), "chat.example.com");
    }

    #[test]
    fn save_config_overwrites_atomically_without_leaving_temp_files() {
        let dir = tempdir().unwrap();
        let cfg_dir = dir.path().join("cfg");
        let store = ClientProfileStore::open_at(cfg_dir.clone(), dir.path().join("data"));

        let mut cfg = ClientConfig {
            display_name: "First".into(),
            ..ClientConfig::default()
        };
        store.save_config(&cfg).unwrap();

        cfg.display_name = "Second".into();
        store.save_config(&cfg).unwrap();

        let reloaded = store.load_config().unwrap();
        assert_eq!(reloaded.display_name, "Second");

        let entries: Vec<_> = fs::read_dir(&cfg_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("config.toml")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.config_path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn saved_server_reads_base64_absent_and_legacy_array_fingerprints() {
        let fp = CertFingerprint::from_bytes([7u8; 32]);
        let base64_toml = format!(
            "name = \"A\"\nhost = \"127.0.0.1\"\nport = 4433\nfingerprint = \"{}\"\n",
            fp.to_base64_url()
        );
        let parsed: SavedServer = toml::from_str(&base64_toml).unwrap();
        assert_eq!(parsed.fingerprint, Some(fp));

        let legacy_toml = format!(
            "name = \"A\"\nhost = \"127.0.0.1\"\nport = 4433\nfingerprint = {:?}\n",
            [7u8; 32]
        );
        let parsed_legacy: SavedServer = toml::from_str(&legacy_toml).unwrap();
        assert_eq!(parsed_legacy.fingerprint, Some(fp));

        let absent_toml = "name = \"WebPKI\"\nhost = \"chat.example.com\"\nport = 4433\n";
        let parsed_absent: SavedServer = toml::from_str(absent_toml).unwrap();
        assert_eq!(parsed_absent.fingerprint, None);

        let short_toml = format!(
            "name = \"A\"\nhost = \"127.0.0.1\"\nport = 4433\nfingerprint = {:?}\n",
            [7u8; 31]
        );
        assert!(toml::from_str::<SavedServer>(&short_toml).is_err());

        let long_toml = format!(
            "name = \"A\"\nhost = \"127.0.0.1\"\nport = 4433\nfingerprint = {:?}\n",
            [7u8; 33]
        );
        assert!(toml::from_str::<SavedServer>(&long_toml).is_err());
    }
}
