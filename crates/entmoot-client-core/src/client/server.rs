//! Server administration, channel, profile, invite, and moderation RPCs on [`ClientSession`].

use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{
    BanInfo, ChannelInfo, ChannelKind, CreateChannelRequest, CreateInviteRequest,
    CreateInviteResponse, CreateSoundboardSoundRequest, DeleteChannelRequest,
    DeleteSoundboardSoundRequest, LeaveServerRequest, ListBansRequest, ListChannelsRequest,
    ListInvitesRequest, ListInvitesResponse, ListUsersRequest, PlaySoundboardSoundRequest,
    RemoveMemberRequest, RenameSoundboardSoundRequest, RevokeInviteRequest, Role, SetAvatarRequest,
    SetDisplayNameRequest, SetMemberRoleRequest, SetServerAvatarRequest,
    SetSoundboardSoundEmojiRequest, SoundboardSoundInfo, UnbanRequest, UpdateChannelRequest,
    UserInfo, client_envelope, server_envelope,
};

use super::{ClientError, ClientSession};

/// Changes to a channel sent with [`ClientSession::update_channel`]; `None` keeps the value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelChanges {
    /// New name.
    pub name: Option<String>,
    /// New voice bitrate cap in kbps (ignored for text channels).
    pub bitrate_cap_kbps: Option<u32>,
    /// New index among the channels of the same kind (`0` = first).
    pub position: Option<u32>,
    /// New AFK timeout in seconds: non-zero makes the channel the server's AFK channel, `0`
    /// an ordinary one (ignored for text channels).
    pub afk_timeout_secs: Option<u32>,
}

impl ClientSession {
    /// Fetches the current list of channels from the server.
    pub async fn list_channels(&mut self) -> Result<Vec<ChannelInfo>, ClientError> {
        match self
            .request(client_envelope::Payload::ListChannels(
                ListChannelsRequest {},
            ))
            .await?
        {
            server_envelope::Payload::ListChannels(resp) => Ok(resp.channels),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListChannelsResponse, got {other:?}"
            ))),
        }
    }

    /// Creates a new text or voice channel (requires Admin or Owner role).
    pub async fn create_channel(
        &mut self,
        name: impl Into<String>,
        kind: ChannelKind,
        bitrate_cap_kbps: u32,
    ) -> Result<ChannelInfo, ClientError> {
        match self
            .request(client_envelope::Payload::CreateChannel(
                CreateChannelRequest {
                    name: name.into(),
                    kind: kind as i32,
                    bitrate_cap_kbps,
                },
            ))
            .await?
        {
            server_envelope::Payload::CreateChannel(resp) => resp.channel.ok_or_else(|| {
                ClientError::UnexpectedResponse("CreateChannelResponse missing channel".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected CreateChannelResponse, got {other:?}"
            ))),
        }
    }

    /// Changes a channel's name, voice bitrate cap or position (requires Admin or Owner role).
    pub async fn update_channel(
        &mut self,
        channel_id: impl Into<String>,
        changes: ChannelChanges,
    ) -> Result<ChannelInfo, ClientError> {
        match self
            .request(client_envelope::Payload::UpdateChannel(
                UpdateChannelRequest {
                    channel_id: channel_id.into(),
                    name: changes.name,
                    bitrate_cap_kbps: changes.bitrate_cap_kbps,
                    position: changes.position,
                    afk_timeout_secs: changes.afk_timeout_secs,
                },
            ))
            .await?
        {
            server_envelope::Payload::UpdateChannel(resp) => resp.channel.ok_or_else(|| {
                ClientError::UnexpectedResponse("UpdateChannelResponse missing channel".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected UpdateChannelResponse, got {other:?}"
            ))),
        }
    }

    /// Deletes a channel and all of its messages (requires Admin or Owner role).
    pub async fn delete_channel(
        &mut self,
        channel_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::DeleteChannel(
                DeleteChannelRequest {
                    channel_id: channel_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::DeleteChannel(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected DeleteChannelResponse, got {other:?}"
            ))),
        }
    }

    /// Leaves the server: we stop being a member, and need a new invite to come back. The server
    /// closes the connection shortly after; call [`Self::close`].
    pub async fn leave_server(&mut self) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::LeaveServer(LeaveServerRequest {}))
            .await?
        {
            server_envelope::Payload::LeaveServer(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected LeaveServerResponse, got {other:?}"
            ))),
        }
    }

    /// Renames us to `display_name` (trimmed by the server, then 1 to 32 characters) and returns
    /// the name as stored. Rejected with `INVALID_ARGUMENT` for other lengths.
    pub async fn set_display_name(&mut self, display_name: &str) -> Result<String, ClientError> {
        match self
            .request(client_envelope::Payload::SetDisplayName(
                SetDisplayNameRequest {
                    display_name: display_name.to_string(),
                },
            ))
            .await?
        {
            server_envelope::Payload::SetDisplayName(resp) => Ok(resp.display_name),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetDisplayNameResponse, got {other:?}"
            ))),
        }
    }

    /// Sets our avatar from the uploaded image `image` (see [`crate::blobs::BlobTransport::upload`]),
    /// or removes it when that is `None`, and returns the avatar's blob. Rejected with `NOT_FOUND`
    /// if the image was not uploaded, unless it is the image the current avatar was made from.
    pub async fn set_avatar(
        &mut self,
        image: Option<BlobHash>,
    ) -> Result<Option<String>, ClientError> {
        match self
            .request(client_envelope::Payload::SetAvatar(SetAvatarRequest {
                image_hash: image.map(|hash| hash.to_string()),
            }))
            .await?
        {
            server_envelope::Payload::SetAvatar(resp) => Ok(resp.avatar_hash),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetAvatarResponse, got {other:?}"
            ))),
        }
    }

    /// Sets the server's avatar from the uploaded image `image` (Admin/Owner only), or removes it
    /// when that is `None`, and returns the server avatar's blob. Rejected with `NOT_FOUND` if
    /// the image was not uploaded, unless it is the image the current server avatar was made from.
    pub async fn set_server_avatar(
        &mut self,
        image: Option<BlobHash>,
    ) -> Result<Option<String>, ClientError> {
        match self
            .request(client_envelope::Payload::SetServerAvatar(
                SetServerAvatarRequest {
                    image_hash: image.map(|hash| hash.to_string()),
                },
            ))
            .await?
        {
            server_envelope::Payload::SetServerAvatar(resp) => Ok(resp.avatar_hash),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetServerAvatarResponse, got {other:?}"
            ))),
        }
    }

    /// Fetches the current server member roster with live online presence.
    pub async fn list_users(&mut self) -> Result<Vec<UserInfo>, ClientError> {
        match self
            .request(client_envelope::Payload::ListUsers(ListUsersRequest {}))
            .await?
        {
            server_envelope::Payload::ListUsers(resp) => Ok(resp.users),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListUsersResponse, got {other:?}"
            ))),
        }
    }

    /// Creates a new server invite code. Members may only invite members, for at most 24 hours.
    pub async fn create_invite(
        &mut self,
        role: Role,
        max_uses: u32,
        expires_in_secs: u64,
    ) -> Result<CreateInviteResponse, ClientError> {
        match self
            .request(client_envelope::Payload::CreateInvite(
                CreateInviteRequest {
                    role: role as i32,
                    max_uses,
                    expires_in_secs,
                },
            ))
            .await?
        {
            server_envelope::Payload::CreateInvite(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected CreateInviteResponse, got {other:?}"
            ))),
        }
    }

    /// Removes `user_id` from the server, banning them with `ban` (requires Admin or Owner
    /// role; Owners can remove anyone but themselves, Admins only Members).
    pub async fn remove_member(
        &mut self,
        user_id: impl Into<String>,
        ban: bool,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::RemoveMember(
                RemoveMemberRequest {
                    user_id: user_id.into(),
                    ban,
                },
            ))
            .await?
        {
            server_envelope::Payload::RemoveMember(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected RemoveMemberResponse, got {other:?}"
            ))),
        }
    }

    /// Gives `user_id` `role` and returns them as they are now (requires Admin or Owner role;
    /// Owners can give anyone but themselves any role, Admins only make Members into Admins).
    pub async fn set_member_role(
        &mut self,
        user_id: impl Into<String>,
        role: Role,
    ) -> Result<UserInfo, ClientError> {
        match self
            .request(client_envelope::Payload::SetMemberRole(
                SetMemberRoleRequest {
                    user_id: user_id.into(),
                    role: role as i32,
                },
            ))
            .await?
        {
            server_envelope::Payload::SetMemberRole(resp) => resp.user.ok_or_else(|| {
                ClientError::UnexpectedResponse("SetMemberRoleResponse missing user".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetMemberRoleResponse, got {other:?}"
            ))),
        }
    }

    /// Lists the invites that can still be used, newest first (requires Admin or Owner role;
    /// Admins see no invites for Owners).
    pub async fn list_invites(&mut self) -> Result<ListInvitesResponse, ClientError> {
        match self
            .request(client_envelope::Payload::ListInvites(ListInvitesRequest {}))
            .await?
        {
            server_envelope::Payload::ListInvites(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListInvitesResponse, got {other:?}"
            ))),
        }
    }

    /// Deletes the invite `code`, so nobody can join with it any more (requires Admin or Owner
    /// role; only Owners can revoke invites for Owners).
    pub async fn revoke_invite(&mut self, code: impl Into<String>) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::RevokeInvite(
                RevokeInviteRequest { code: code.into() },
            ))
            .await?
        {
            server_envelope::Payload::RevokeInvite(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected RevokeInviteResponse, got {other:?}"
            ))),
        }
    }

    /// Lists the people banned from the server, most recently banned first (requires Admin or
    /// Owner role).
    pub async fn list_bans(&mut self) -> Result<Vec<BanInfo>, ClientError> {
        match self
            .request(client_envelope::Payload::ListBans(ListBansRequest {}))
            .await?
        {
            server_envelope::Payload::ListBans(resp) => Ok(resp.bans),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListBansResponse, got {other:?}"
            ))),
        }
    }

    /// Lifts the ban on `user_id` (requires Admin or Owner role). They still need a new invite
    /// to come back.
    pub async fn unban(&mut self, user_id: impl Into<String>) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::Unban(UnbanRequest {
                user_id: user_id.into(),
            }))
            .await?
        {
            server_envelope::Payload::Unban(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected UnbanResponse, got {other:?}"
            ))),
        }
    }

    /// Registers a previously uploaded audio blob as a soundboard clip on the server, named
    /// `name` and shown with `emoji` (empty for none).
    pub async fn create_soundboard_sound(
        &mut self,
        name: impl Into<String>,
        emoji: impl Into<String>,
        blob_hash: BlobHash,
    ) -> Result<SoundboardSoundInfo, ClientError> {
        match self
            .request(client_envelope::Payload::CreateSoundboardSound(
                CreateSoundboardSoundRequest {
                    name: name.into(),
                    blob_hash: blob_hash.to_string(),
                    emoji: emoji.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::CreateSoundboardSound(resp) => resp.sound.ok_or_else(|| {
                ClientError::UnexpectedResponse(
                    "CreateSoundboardSoundResponse missing sound".into(),
                )
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected CreateSoundboardSoundResponse, got {other:?}"
            ))),
        }
    }

    /// Renames a soundboard clip (uploader or Admin/Owner only) and returns it as renamed.
    pub async fn rename_soundboard_sound(
        &mut self,
        sound_id: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<SoundboardSoundInfo, ClientError> {
        match self
            .request(client_envelope::Payload::RenameSoundboardSound(
                RenameSoundboardSoundRequest {
                    sound_id: sound_id.into(),
                    name: name.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::RenameSoundboardSound(resp) => resp.sound.ok_or_else(|| {
                ClientError::UnexpectedResponse(
                    "RenameSoundboardSoundResponse missing sound".into(),
                )
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected RenameSoundboardSoundResponse, got {other:?}"
            ))),
        }
    }

    /// Sets a soundboard clip's emoji, or removes it when `emoji` is empty (uploader or
    /// Admin/Owner only), and returns the clip as changed.
    pub async fn set_soundboard_sound_emoji(
        &mut self,
        sound_id: impl Into<String>,
        emoji: impl Into<String>,
    ) -> Result<SoundboardSoundInfo, ClientError> {
        match self
            .request(client_envelope::Payload::SetSoundboardSoundEmoji(
                SetSoundboardSoundEmojiRequest {
                    sound_id: sound_id.into(),
                    emoji: emoji.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::SetSoundboardSoundEmoji(resp) => {
                resp.sound.ok_or_else(|| {
                    ClientError::UnexpectedResponse(
                        "SetSoundboardSoundEmojiResponse missing sound".into(),
                    )
                })
            }
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetSoundboardSoundEmojiResponse, got {other:?}"
            ))),
        }
    }

    /// Deletes a soundboard clip (uploader or Admin/Owner only).
    pub async fn delete_soundboard_sound(
        &mut self,
        sound_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::DeleteSoundboardSound(
                DeleteSoundboardSoundRequest {
                    sound_id: sound_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::DeleteSoundboardSound(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected DeleteSoundboardSoundResponse, got {other:?}"
            ))),
        }
    }

    /// Plays a soundboard clip to everyone in the caller's active voice channel.
    pub async fn play_soundboard_sound(
        &mut self,
        sound_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::PlaySoundboardSound(
                PlaySoundboardSoundRequest {
                    sound_id: sound_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::PlaySoundboardSound(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected PlaySoundboardSoundResponse, got {other:?}"
            ))),
        }
    }
}
