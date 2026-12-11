//! Channel administration: validated create, update and delete, with the full channel list
//! pushed to every connected session after each change.

use std::ops::RangeInclusive;

use entmoot_proto::wire::{ChannelInfo, ChannelKind};
use tokio::sync::{Mutex, watch};
use tracing::warn;

use crate::db::{ChannelChanges, ChannelRow, Database};

/// Longest channel name, in Unicode scalar values.
pub const MAX_CHANNEL_NAME_CHARS: usize = 64;
/// Voice bitrate caps a channel may have, in kbps (the client's Opus bitrate range).
pub const VOICE_BITRATE_CAP_RANGE_KBPS: RangeInclusive<u32> = 16..=510;
/// Bitrate cap of a voice channel created without one.
pub const DEFAULT_VOICE_BITRATE_CAP_KBPS: u32 = 256;
/// AFK timeouts the AFK channel may have, in seconds: a minute to a day.
pub const AFK_TIMEOUT_RANGE_SECS: RangeInclusive<u32> = 60..=86_400;

/// Why a channel change was refused.
#[derive(Debug)]
pub enum ChannelError {
    /// The channel does not exist.
    NotFound,
    /// A name or bitrate cap failed validation.
    InvalidArgument(String),
    /// The database failed.
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for ChannelError {
    fn from(value: anyhow::Error) -> Self {
        Self::Internal(value)
    }
}

/// A requested channel change, as received and before validation.
#[derive(Debug, Clone, Default)]
pub struct ChannelUpdate {
    /// New name.
    pub name: Option<String>,
    /// New voice bitrate cap (ignored for text channels).
    pub bitrate_cap_kbps: Option<u32>,
    /// New index among the channels of the same kind.
    pub position: Option<u32>,
    /// New AFK timeout in seconds; `0` makes the channel an ordinary one (ignored for text
    /// channels).
    pub afk_timeout_secs: Option<u32>,
}

/// Creates, changes and deletes channels, and publishes the channel list after each change.
pub struct ChannelDirectory {
    db: Database,
    /// Held from a change until its list is published, so lists go out in the order the
    /// changes were made.
    changes: Mutex<()>,
    /// The channel list after the latest change.
    updates: watch::Sender<Vec<ChannelInfo>>,
}

impl ChannelDirectory {
    /// Creates a directory over the channels in `db`.
    pub fn new(db: Database) -> Self {
        Self {
            db,
            changes: Mutex::new(()),
            updates: watch::Sender::new(Vec::new()),
        }
    }

    /// Subscribes to channel list changes made from now on.
    ///
    /// Subscribe before reading a snapshot of the channels: every change committed after the
    /// snapshot was read is then also seen as a change.
    pub fn subscribe(&self) -> watch::Receiver<Vec<ChannelInfo>> {
        self.updates.subscribe()
    }

    /// Creates a channel at the end of its kind's list. A voice channel created with a bitrate
    /// cap of `0` gets [`DEFAULT_VOICE_BITRATE_CAP_KBPS`]; text channels have none.
    pub async fn create(
        &self,
        name: &str,
        kind: ChannelKind,
        bitrate_cap_kbps: u32,
    ) -> Result<ChannelRow, ChannelError> {
        let name = validate_channel_name(name)?;
        let bitrate_cap_kbps = match kind {
            ChannelKind::ChannelText => 0,
            ChannelKind::ChannelVoice if bitrate_cap_kbps == 0 => DEFAULT_VOICE_BITRATE_CAP_KBPS,
            ChannelKind::ChannelVoice => validate_bitrate_cap(bitrate_cap_kbps)?,
        };
        let _change = self.changes.lock().await;
        let channel = self.db.create_channel(name, kind, bitrate_cap_kbps).await?;
        self.publish().await;
        Ok(channel)
    }

    /// Applies `update` to a channel and returns it as changed.
    pub async fn update(
        &self,
        channel_id: &str,
        update: ChannelUpdate,
    ) -> Result<ChannelRow, ChannelError> {
        let name = update
            .name
            .as_deref()
            .map(validate_channel_name)
            .transpose()?
            .map(str::to_string);
        let bitrate_cap_kbps = update
            .bitrate_cap_kbps
            .map(validate_bitrate_cap)
            .transpose()?;
        let afk_timeout_secs = update
            .afk_timeout_secs
            .map(validate_afk_timeout)
            .transpose()?;

        let _change = self.changes.lock().await;
        let current = self
            .db
            .find_channel_by_id(channel_id)
            .await?
            .ok_or(ChannelError::NotFound)?;
        let changes = ChannelChanges {
            name,
            bitrate_cap_kbps: bitrate_cap_kbps
                .filter(|_| current.kind == ChannelKind::ChannelVoice),
            position: update.position,
            afk_timeout_secs: afk_timeout_secs
                .filter(|_| current.kind == ChannelKind::ChannelVoice),
        };
        let channel = self
            .db
            .update_channel(channel_id, &changes)
            .await?
            .ok_or(ChannelError::NotFound)?;
        self.publish().await;
        Ok(channel)
    }

    /// Deletes a channel with its messages and returns it. Emptying a deleted voice channel's
    /// room is up to the caller.
    pub async fn delete(&self, channel_id: &str) -> Result<ChannelRow, ChannelError> {
        let _change = self.changes.lock().await;
        let channel = self
            .db
            .delete_channel(channel_id)
            .await?
            .ok_or(ChannelError::NotFound)?;
        self.publish().await;
        Ok(channel)
    }

    /// Sends the current channel list to every subscriber. Call with `changes` held.
    async fn publish(&self) {
        match self.db.list_channels().await {
            Ok(channels) => {
                self.updates
                    .send_replace(channels.iter().map(ChannelRow::to_wire).collect());
            }
            Err(e) => warn!(error = %e, "failed to list channels after a change; not pushed"),
        }
    }
}

/// Trims `name` and checks it is 1..=[`MAX_CHANNEL_NAME_CHARS`] characters without control
/// characters.
pub fn validate_channel_name(name: &str) -> Result<&str, ChannelError> {
    let name = name.trim();
    let len = name.chars().count();
    if len == 0 || len > MAX_CHANNEL_NAME_CHARS {
        return Err(ChannelError::InvalidArgument(format!(
            "channel name must be 1..={MAX_CHANNEL_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(ChannelError::InvalidArgument(
            "channel name must not contain control characters".into(),
        ));
    }
    Ok(name)
}

/// Checks a voice bitrate cap is within [`VOICE_BITRATE_CAP_RANGE_KBPS`].
pub fn validate_bitrate_cap(kbps: u32) -> Result<u32, ChannelError> {
    if VOICE_BITRATE_CAP_RANGE_KBPS.contains(&kbps) {
        Ok(kbps)
    } else {
        Err(ChannelError::InvalidArgument(format!(
            "voice bitrate cap must be {}..={} kbps",
            VOICE_BITRATE_CAP_RANGE_KBPS.start(),
            VOICE_BITRATE_CAP_RANGE_KBPS.end()
        )))
    }
}

/// Checks an AFK timeout is `0` (no AFK channel) or within [`AFK_TIMEOUT_RANGE_SECS`].
pub fn validate_afk_timeout(secs: u32) -> Result<u32, ChannelError> {
    if secs == 0 || AFK_TIMEOUT_RANGE_SECS.contains(&secs) {
        Ok(secs)
    } else {
        Err(ChannelError::InvalidArgument(format!(
            "AFK timeout must be 0 or {}..={} seconds",
            AFK_TIMEOUT_RANGE_SECS.start(),
            AFK_TIMEOUT_RANGE_SECS.end()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_names_are_trimmed_and_bounded() {
        assert_eq!(validate_channel_name("  gaming  ").unwrap(), "gaming");
        assert_eq!(
            validate_channel_name(&"ü".repeat(MAX_CHANNEL_NAME_CHARS)).unwrap(),
            "ü".repeat(MAX_CHANNEL_NAME_CHARS)
        );
        for bad in ["", "   ", "two\nlines", "tab\there"] {
            assert!(validate_channel_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_channel_name(&"x".repeat(MAX_CHANNEL_NAME_CHARS + 1)).is_err());
    }

    #[test]
    fn bitrate_caps_must_be_valid_opus_bitrates() {
        assert_eq!(validate_bitrate_cap(16).unwrap(), 16);
        assert_eq!(validate_bitrate_cap(510).unwrap(), 510);
        assert!(validate_bitrate_cap(0).is_err());
        assert!(validate_bitrate_cap(511).is_err());
    }

    #[test]
    fn afk_timeouts_are_off_or_a_minute_to_a_day() {
        assert_eq!(validate_afk_timeout(0).unwrap(), 0);
        assert_eq!(validate_afk_timeout(60).unwrap(), 60);
        assert_eq!(validate_afk_timeout(86_400).unwrap(), 86_400);
        assert!(validate_afk_timeout(59).is_err());
        assert!(validate_afk_timeout(86_401).is_err());
    }

    #[tokio::test]
    async fn changes_are_validated_and_published_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("entmoot.db"))
            .await
            .unwrap();
        db.ensure_defaults().await.unwrap();
        let directory = ChannelDirectory::new(db);
        let mut rx = directory.subscribe();
        assert!(!rx.has_changed().unwrap());

        let voice = directory
            .create(" Studio ", ChannelKind::ChannelVoice, 0)
            .await
            .unwrap();
        assert_eq!(
            (voice.name.as_str(), voice.bitrate_cap_kbps),
            ("Studio", DEFAULT_VOICE_BITRATE_CAP_KBPS)
        );
        let text = directory
            .create("memes", ChannelKind::ChannelText, 320)
            .await
            .unwrap();
        assert_eq!(text.bitrate_cap_kbps, 0);
        assert_eq!(rx.borrow_and_update().len(), 4);

        // Text channels keep no bitrate cap; voice channels take a valid one.
        let text = directory
            .update(
                &text.id,
                ChannelUpdate {
                    name: Some("dank memes".into()),
                    bitrate_cap_kbps: Some(96),
                    position: Some(0),
                    afk_timeout_secs: Some(600),
                },
            )
            .await
            .unwrap();
        // Nor are they ever the AFK channel.
        assert_eq!(
            (text.bitrate_cap_kbps, text.position, text.afk_timeout_secs),
            (0, 0, 0)
        );
        let voice = directory
            .update(
                &voice.id,
                ChannelUpdate {
                    bitrate_cap_kbps: Some(96),
                    ..ChannelUpdate::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(voice.bitrate_cap_kbps, 96);
        let names: Vec<String> = rx
            .borrow_and_update()
            .iter()
            .map(|c| c.name.clone())
            .collect();
        assert_eq!(names, ["dank memes", "general", "Lounge", "Studio"]);

        // Refused changes publish nothing.
        assert!(matches!(
            directory.create("", ChannelKind::ChannelText, 0).await,
            Err(ChannelError::InvalidArgument(_))
        ));
        assert!(matches!(
            directory
                .update(
                    &voice.id,
                    ChannelUpdate {
                        bitrate_cap_kbps: Some(1000),
                        ..ChannelUpdate::default()
                    }
                )
                .await,
            Err(ChannelError::InvalidArgument(_))
        ));
        assert!(matches!(
            directory.update("missing", ChannelUpdate::default()).await,
            Err(ChannelError::NotFound)
        ));
        assert!(matches!(
            directory.delete("missing").await,
            Err(ChannelError::NotFound)
        ));
        assert!(!rx.has_changed().unwrap());

        directory.delete(&voice.id).await.unwrap();
        assert_eq!(rx.borrow_and_update().len(), 3);
    }
}
