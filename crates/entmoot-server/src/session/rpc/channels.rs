//! Channel requests: listing them, and for admins and owners, creating, changing and deleting
//! them.

use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    ChannelKind, CreateChannelRequest, CreateChannelResponse, DeleteChannelRequest,
    DeleteChannelResponse, ListChannelsResponse, UpdateChannelRequest, UpdateChannelResponse,
};
use tracing::{debug, info, warn};

use super::{RpcCtx, db_err_payload, error_payload, is_admin_or_owner};
use crate::channels::{ChannelError, ChannelUpdate};

impl RpcCtx<'_> {
    pub(super) async fn list_channels(&self) -> Reply {
        match self.state.db.list_channels().await {
            Ok(channels) => Reply::ListChannels(ListChannelsResponse {
                channels: channels.into_iter().map(|c| c.to_wire()).collect(),
            }),
            Err(e) => db_err_payload(&self.user.id, "list channels", e),
        }
    }

    pub(super) async fn create_channel(&self, req: CreateChannelRequest) -> Reply {
        let user = self.user;
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        if !is_admin_or_owner(role) {
            warn!(user_id = %user.id, "non-admin attempted to create channel");
            return error_payload("FORBIDDEN", "only admins and owners can create channels");
        }
        let kind = ChannelKind::try_from(req.kind).unwrap_or(ChannelKind::ChannelText);
        match self
            .state
            .channels
            .create(&req.name, kind, req.bitrate_cap_kbps)
            .await
        {
            Ok(ch) => {
                info!(user_id = %user.id, channel_id = %ch.id, name = %ch.name, ?kind, "channel created");
                Reply::CreateChannel(CreateChannelResponse {
                    channel: Some(ch.to_wire()),
                })
            }
            Err(e) => channel_err_payload(&user.id, e),
        }
    }

    pub(super) async fn update_channel(&self, req: UpdateChannelRequest) -> Reply {
        let user = self.user;
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        if !is_admin_or_owner(role) {
            warn!(user_id = %user.id, channel_id = %req.channel_id, "non-admin attempted to change channel");
            return error_payload("FORBIDDEN", "only admins and owners can change channels");
        }
        let update = ChannelUpdate {
            name: req.name,
            bitrate_cap_kbps: req.bitrate_cap_kbps,
            position: req.position,
            afk_timeout_secs: req.afk_timeout_secs,
        };
        match self.state.channels.update(&req.channel_id, update).await {
            Ok(ch) => {
                info!(
                    user_id = %user.id,
                    channel_id = %ch.id,
                    name = %ch.name,
                    position = ch.position,
                    bitrate_cap_kbps = ch.bitrate_cap_kbps,
                    afk_timeout_secs = ch.afk_timeout_secs,
                    "channel changed"
                );
                Reply::UpdateChannel(UpdateChannelResponse {
                    channel: Some(ch.to_wire()),
                })
            }
            Err(e) => channel_err_payload(&user.id, e),
        }
    }

    pub(super) async fn delete_channel(&self, req: DeleteChannelRequest) -> Reply {
        let user = self.user;
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        if !is_admin_or_owner(role) {
            warn!(user_id = %user.id, channel_id = %req.channel_id, "non-admin attempted to delete channel");
            return error_payload("FORBIDDEN", "only admins and owners can delete channels");
        }
        match self.state.channels.delete(&req.channel_id).await {
            Ok(ch) => {
                let removed_from_voice = if ch.kind == ChannelKind::ChannelVoice {
                    self.state.sfu.close_voice_room(&ch.id).await
                } else {
                    0
                };
                info!(
                    user_id = %user.id,
                    channel_id = %ch.id,
                    name = %ch.name,
                    removed_from_voice,
                    "channel deleted"
                );
                Reply::DeleteChannel(DeleteChannelResponse {})
            }
            Err(e) => channel_err_payload(&user.id, e),
        }
    }
}

fn channel_err_payload(user_id: &str, err: ChannelError) -> Reply {
    match err {
        ChannelError::NotFound => error_payload("NOT_FOUND", "channel does not exist"),
        ChannelError::InvalidArgument(msg) => {
            debug!(%user_id, reason = %msg, "rejected channel change");
            error_payload("INVALID_ARGUMENT", msg)
        }
        ChannelError::Internal(e) => {
            warn!(%user_id, error = %e, "channel change failed");
            error_payload("INTERNAL", "internal database error")
        }
    }
}
