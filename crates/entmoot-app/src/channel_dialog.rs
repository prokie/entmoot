//! State of the channel dialog, used to create a channel or to rename, re-cap, move and delete
//! one, or to make a voice channel the server's AFK channel (Admins and Owners only; the server
//! enforces it).

use entmoot_client_core::{ChannelChanges, ClientCommand};
use entmoot_proto::wire::{ChannelInfo, ChannelKind};

/// Longest channel name the server accepts, in characters.
pub const MAX_CHANNEL_NAME_CHARS: usize = 64;
/// Voice bitrate caps offered in the dialog, in kbps.
pub const BITRATE_CAP_PRESETS_KBPS: [u32; 7] = [64, 96, 128, 192, 256, 320, 510];
/// Bitrate cap preselected for a new voice channel.
pub const DEFAULT_BITRATE_CAP_KBPS: u32 = 256;
/// AFK timeouts offered for a voice channel, in seconds; 0 means it is not the AFK channel.
pub const AFK_TIMEOUT_PRESETS_SECS: [u32; 5] = [0, 5 * 60, 15 * 60, 30 * 60, 60 * 60];

/// Whether the dialog creates a channel or edits an existing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelDialogMode {
    /// Creating a new channel.
    Create,
    /// Editing the channel with this ID.
    Edit {
        /// The channel being edited.
        channel_id: String,
    },
}

/// Input to the open channel dialog.
#[derive(Debug, Clone)]
pub enum ChannelDialogMsg {
    /// The kind of channel to create.
    Kind(ChannelKind),
    /// The name field changed.
    Name(String),
    /// A bitrate cap preset was picked.
    BitrateCap(u32),
    /// An AFK timeout preset was picked, in seconds (0 = not the AFK channel).
    AfkTimeout(u32),
    /// Create, or save the changed name, bitrate cap and AFK timeout.
    Submit,
    /// Close without saving.
    Close,
    /// Move the edited channel to this index among channels of its kind, right away.
    Move(u32),
    /// Ask for (`true`) or back out of (`false`) deleting the edited channel.
    ArmDelete(bool),
    /// Delete the edited channel.
    ConfirmDelete,
}

/// What the app does after the dialog handled a message.
#[derive(Debug)]
pub enum DialogOutcome {
    /// Keep the dialog open.
    Keep,
    /// Keep the dialog open and send this command.
    Send(ClientCommand),
    /// Close the dialog, sending this command first if there is one.
    Close(Option<ClientCommand>),
}

/// The open channel dialog.
#[derive(Debug, Clone)]
pub struct ChannelDialog {
    /// Create or edit.
    pub mode: ChannelDialogMode,
    /// Kind of the channel (only changeable while creating).
    pub kind: ChannelKind,
    /// Name being typed.
    pub name: String,
    /// Voice bitrate cap picked, in kbps.
    pub bitrate_cap_kbps: u32,
    /// Idle seconds before members are moved here, or 0 if this is not the AFK channel.
    pub afk_timeout_secs: u32,
    /// Whether the delete button was pressed once and now asks for confirmation.
    pub confirm_delete: bool,
    /// The edited channel as it was when the dialog opened.
    saved: Option<Saved>,
}

/// The editable fields of a channel as the server has them.
#[derive(Debug, Clone)]
struct Saved {
    name: String,
    bitrate_cap_kbps: u32,
    afk_timeout_secs: u32,
}

impl ChannelDialog {
    /// A dialog creating a channel of `kind`.
    pub fn create(kind: ChannelKind) -> Self {
        Self {
            mode: ChannelDialogMode::Create,
            kind,
            name: String::new(),
            bitrate_cap_kbps: DEFAULT_BITRATE_CAP_KBPS,
            afk_timeout_secs: 0,
            confirm_delete: false,
            saved: None,
        }
    }

    /// A dialog editing `channel`.
    pub fn edit(channel: &ChannelInfo) -> Self {
        Self {
            mode: ChannelDialogMode::Edit {
                channel_id: channel.id.clone(),
            },
            kind: channel.kind(),
            name: channel.name.clone(),
            bitrate_cap_kbps: channel.bitrate_cap_kbps,
            afk_timeout_secs: channel.afk_timeout_secs,
            confirm_delete: false,
            saved: Some(Saved {
                name: channel.name.clone(),
                bitrate_cap_kbps: channel.bitrate_cap_kbps,
                afk_timeout_secs: channel.afk_timeout_secs,
            }),
        }
    }

    /// The edited channel's ID, if editing.
    pub fn editing_channel_id(&self) -> Option<&str> {
        match &self.mode {
            ChannelDialogMode::Create => None,
            ChannelDialogMode::Edit { channel_id } => Some(channel_id),
        }
    }

    /// Why the typed name would be refused, once there is something to complain about.
    pub fn name_error(&self) -> Option<String> {
        let name = self.name.trim();
        if name.chars().count() > MAX_CHANNEL_NAME_CHARS {
            Some(format!(
                "Names can be at most {MAX_CHANNEL_NAME_CHARS} characters."
            ))
        } else if name.chars().any(char::is_control) {
            Some("Names cannot contain line breaks or tabs.".to_string())
        } else {
            None
        }
    }

    /// Whether Create / Save does anything: the name is valid and, when editing, something
    /// changed.
    pub fn can_submit(&self) -> bool {
        !self.name.trim().is_empty()
            && self.name_error().is_none()
            && (self.saved.is_none() || self.changes() != ChannelChanges::default())
    }

    /// The fields that differ from the edited channel's saved ones.
    fn changes(&self) -> ChannelChanges {
        let Some(saved) = &self.saved else {
            return ChannelChanges::default();
        };
        let new_name = self.name.trim();
        let is_voice = self.kind == ChannelKind::ChannelVoice;
        ChannelChanges {
            name: (new_name != saved.name).then(|| new_name.to_string()),
            bitrate_cap_kbps: (is_voice && self.bitrate_cap_kbps != saved.bitrate_cap_kbps)
                .then_some(self.bitrate_cap_kbps),
            position: None,
            afk_timeout_secs: (is_voice && self.afk_timeout_secs != saved.afk_timeout_secs)
                .then_some(self.afk_timeout_secs),
        }
    }

    /// Applies `msg` and says what the app should do next.
    pub fn update(&mut self, msg: ChannelDialogMsg) -> DialogOutcome {
        match msg {
            ChannelDialogMsg::Kind(kind) => {
                if self.mode == ChannelDialogMode::Create {
                    self.kind = kind;
                }
            }
            ChannelDialogMsg::Name(name) => self.name = name,
            ChannelDialogMsg::BitrateCap(kbps) => self.bitrate_cap_kbps = kbps,
            ChannelDialogMsg::AfkTimeout(secs) => self.afk_timeout_secs = secs,
            ChannelDialogMsg::Submit => {
                if !self.can_submit() {
                    return DialogOutcome::Keep;
                }
                let cmd = match &self.mode {
                    ChannelDialogMode::Create => ClientCommand::CreateChannel {
                        name: self.name.trim().to_string(),
                        kind: self.kind,
                        bitrate_cap_kbps: match self.kind {
                            ChannelKind::ChannelText => 0,
                            ChannelKind::ChannelVoice => self.bitrate_cap_kbps,
                        },
                    },
                    ChannelDialogMode::Edit { channel_id } => ClientCommand::UpdateChannel {
                        channel_id: channel_id.clone(),
                        changes: self.changes(),
                    },
                };
                return DialogOutcome::Close(Some(cmd));
            }
            ChannelDialogMsg::Close => return DialogOutcome::Close(None),
            ChannelDialogMsg::Move(position) => {
                if let Some(channel_id) = self.editing_channel_id() {
                    return DialogOutcome::Send(ClientCommand::UpdateChannel {
                        channel_id: channel_id.to_string(),
                        changes: ChannelChanges {
                            position: Some(position),
                            ..ChannelChanges::default()
                        },
                    });
                }
            }
            ChannelDialogMsg::ArmDelete(armed) => self.confirm_delete = armed,
            ChannelDialogMsg::ConfirmDelete => {
                if self.confirm_delete
                    && let Some(channel_id) = self.editing_channel_id()
                {
                    return DialogOutcome::Close(Some(ClientCommand::DeleteChannel {
                        channel_id: channel_id.to_string(),
                    }));
                }
            }
        }
        DialogOutcome::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice_channel() -> ChannelInfo {
        ChannelInfo {
            id: "studio".into(),
            name: "Studio".into(),
            kind: ChannelKind::ChannelVoice as i32,
            position: 1,
            bitrate_cap_kbps: 256,
            afk_timeout_secs: 0,
        }
    }

    #[test]
    fn creating_needs_a_valid_name_and_sends_the_trimmed_one() {
        let mut dialog = ChannelDialog::create(ChannelKind::ChannelText);
        assert!(!dialog.can_submit());
        assert!(matches!(
            dialog.update(ChannelDialogMsg::Submit),
            DialogOutcome::Keep
        ));

        dialog.update(ChannelDialogMsg::Name(
            "x".repeat(MAX_CHANNEL_NAME_CHARS + 1),
        ));
        assert!(dialog.name_error().is_some());
        assert!(!dialog.can_submit());

        dialog.update(ChannelDialogMsg::Name("  Gaming ".into()));
        dialog.update(ChannelDialogMsg::Kind(ChannelKind::ChannelVoice));
        dialog.update(ChannelDialogMsg::BitrateCap(320));
        match dialog.update(ChannelDialogMsg::Submit) {
            DialogOutcome::Close(Some(ClientCommand::CreateChannel {
                name,
                kind,
                bitrate_cap_kbps,
            })) => {
                assert_eq!(name, "Gaming");
                assert_eq!(kind, ChannelKind::ChannelVoice);
                assert_eq!(bitrate_cap_kbps, 320);
            }
            other => panic!("expected CreateChannel, got {other:?}"),
        }
    }

    #[test]
    fn editing_sends_only_what_changed() {
        let mut dialog = ChannelDialog::edit(&voice_channel());
        // Nothing changed yet, and the kind of an existing channel is fixed.
        assert!(!dialog.can_submit());
        dialog.update(ChannelDialogMsg::Kind(ChannelKind::ChannelText));
        assert_eq!(dialog.kind, ChannelKind::ChannelVoice);

        dialog.update(ChannelDialogMsg::Name("Studio ".into()));
        assert!(!dialog.can_submit());
        dialog.update(ChannelDialogMsg::BitrateCap(96));
        match dialog.update(ChannelDialogMsg::Submit) {
            DialogOutcome::Close(Some(ClientCommand::UpdateChannel {
                channel_id,
                changes,
            })) => {
                assert_eq!(channel_id, "studio");
                assert_eq!(
                    changes,
                    ChannelChanges {
                        bitrate_cap_kbps: Some(96),
                        ..ChannelChanges::default()
                    }
                );
            }
            other => panic!("expected UpdateChannel, got {other:?}"),
        }
    }

    #[test]
    fn the_afk_timeout_is_saved_with_the_other_changes() {
        let mut dialog = ChannelDialog::edit(&voice_channel());
        dialog.update(ChannelDialogMsg::AfkTimeout(AFK_TIMEOUT_PRESETS_SECS[2]));
        assert!(dialog.can_submit());
        match dialog.update(ChannelDialogMsg::Submit) {
            DialogOutcome::Close(Some(ClientCommand::UpdateChannel { changes, .. })) => {
                assert_eq!(
                    changes,
                    ChannelChanges {
                        afk_timeout_secs: Some(15 * 60),
                        ..ChannelChanges::default()
                    }
                );
            }
            other => panic!("expected UpdateChannel, got {other:?}"),
        }

        // Turning it back off is a change too; picking the saved value again is not.
        let afk = ChannelInfo {
            afk_timeout_secs: 300,
            ..voice_channel()
        };
        let mut dialog = ChannelDialog::edit(&afk);
        dialog.update(ChannelDialogMsg::AfkTimeout(0));
        dialog.update(ChannelDialogMsg::AfkTimeout(300));
        assert!(!dialog.can_submit());
        dialog.update(ChannelDialogMsg::AfkTimeout(0));
        match dialog.update(ChannelDialogMsg::Submit) {
            DialogOutcome::Close(Some(ClientCommand::UpdateChannel { changes, .. })) => {
                assert_eq!(changes.afk_timeout_secs, Some(0));
            }
            other => panic!("expected UpdateChannel, got {other:?}"),
        }
    }

    #[test]
    fn moves_are_sent_at_once_and_deleting_needs_confirmation() {
        let mut dialog = ChannelDialog::edit(&voice_channel());
        match dialog.update(ChannelDialogMsg::Move(0)) {
            DialogOutcome::Send(ClientCommand::UpdateChannel { changes, .. }) => {
                assert_eq!(changes.position, Some(0));
            }
            other => panic!("expected a move, got {other:?}"),
        }

        assert!(matches!(
            dialog.update(ChannelDialogMsg::ConfirmDelete),
            DialogOutcome::Keep
        ));
        dialog.update(ChannelDialogMsg::ArmDelete(true));
        assert!(matches!(
            dialog.update(ChannelDialogMsg::ConfirmDelete),
            DialogOutcome::Close(Some(ClientCommand::DeleteChannel { channel_id })) if channel_id == "studio"
        ));
    }
}
