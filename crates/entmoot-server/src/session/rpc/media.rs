//! Voice and video requests: joining and leaving voice channels, mute state, and publishing and
//! watching video streams. The SFU does the work.

use std::sync::Arc;

use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    ChannelKind, JoinVoiceRequest, JoinVoiceResponse, KickFromVoiceRequest, KickFromVoiceResponse,
    LeaveVoiceResponse, MoveVoiceUserRequest, MoveVoiceUserResponse, RequestKeyframe,
    SetVoiceStateRequest, SetVoiceStateResponse, StartVideoStreamRequest, StartVideoStreamResponse,
    StopVideoStreamRequest, StopVideoStreamResponse, SubscribeVideoRequest, SubscribeVideoResponse,
    UnsubscribeVideoRequest, UnsubscribeVideoResponse, VideoCodec, VideoStreamKind,
};
use entmoot_sfu::{JoinVoicePeer, SfuError, StartVideoStreamParams};
use tracing::{info, warn};

use super::{RpcCtx, db_err_payload, error_payload, is_admin_or_owner};

impl RpcCtx<'_> {
    pub(super) async fn join_voice(&self, req: JoinVoiceRequest) -> Reply {
        let (state, user) = (self.state, self.user);
        let ch = match state.db.find_channel_by_id(&req.channel_id).await {
            Ok(Some(ch)) if ch.kind == ChannelKind::ChannelVoice => ch,
            Ok(Some(_)) => {
                warn!(user_id = %user.id, channel_id = %req.channel_id, "attempted to join non-voice channel");
                return error_payload("INVALID_ARGUMENT", "target channel is not a voice channel");
            }
            Ok(None) => {
                warn!(user_id = %user.id, channel_id = %req.channel_id, "attempted to join unknown channel");
                return error_payload("NOT_FOUND", "voice channel does not exist");
            }
            Err(e) => return db_err_payload(&user.id, "join voice", e),
        };
        // They may have renamed themselves since they authenticated.
        let display_name = match state.db.find_user_by_id(&user.id).await {
            Ok(Some(current)) => current.display_name,
            _ => user.display_name.clone(),
        };
        let outcome = state
            .sfu
            .join_voice(
                ch.id,
                JoinVoicePeer {
                    connection_id: self.connection_id,
                    user_id: user.id.clone(),
                    display_name,
                    self_muted: req.self_muted,
                    self_deafened: req.self_deafened,
                    capabilities: self.capabilities.cloned(),
                    sink: Arc::clone(self.sink),
                    events_tx: self.voice_ev_tx.clone(),
                    video_tx: self.video_tx.clone(),
                },
            )
            .await;
        // A channel deleted between the lookup and the join has had its room closed already, so
        // this join would leave us in a room nobody can see.
        if matches!(
            state.db.find_channel_by_id(&outcome.channel_id).await,
            Ok(None)
        ) {
            state.sfu.leave_voice(&user.id, self.connection_id).await;
            warn!(user_id = %user.id, channel_id = %outcome.channel_id, "voice channel was deleted while joining");
            return error_payload("NOT_FOUND", "voice channel does not exist");
        }
        Reply::JoinVoice(JoinVoiceResponse {
            channel_id: outcome.channel_id,
            assigned_voice_track_id: outcome.assigned_voice_track_id,
            participants: outcome.participants,
            active_streams: outcome.active_streams,
            active_speaker_user_ids: outcome.active_speaker_user_ids,
        })
    }

    pub(super) async fn leave_voice(&self) -> Reply {
        self.state
            .sfu
            .leave_voice(&self.user.id, self.connection_id)
            .await;
        Reply::LeaveVoice(LeaveVoiceResponse {})
    }

    /// Removes another member from their voice channel. Admins and Owners only, and Admins
    /// cannot remove Owners.
    pub(super) async fn kick_from_voice(&self, req: KickFromVoiceRequest) -> Reply {
        let actor = self.user;
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        if !is_admin_or_owner(role) {
            warn!(user_id = %actor.id, target_user_id = %req.user_id, "non-admin attempted to kick from voice");
            return error_payload(
                "FORBIDDEN",
                "only admins and owners can remove people from voice",
            );
        }
        if req.user_id == actor.id {
            return error_payload(
                "INVALID_ARGUMENT",
                "leave voice instead of kicking yourself",
            );
        }
        let target = match self.state.db.find_user_by_id(&req.user_id).await {
            Ok(Some(target)) => target,
            Ok(None) => return error_payload("NOT_FOUND", "no such member"),
            Err(e) => return db_err_payload(&actor.id, "kick from voice", e),
        };
        // Roles are numbered by rank: Member < Admin < Owner.
        if (target.role as i32) > (role as i32) {
            warn!(user_id = %actor.id, target_user_id = %target.id, "admin attempted to kick an owner from voice");
            return error_payload("FORBIDDEN", "admins cannot remove owners from voice");
        }
        match self.state.sfu.kick_from_voice(&target.id, &actor.id).await {
            Some(channel_id) => {
                info!(user_id = %actor.id, target_user_id = %target.id, %channel_id, "kicked member from voice");
                Reply::KickFromVoice(KickFromVoiceResponse {})
            }
            None => error_payload("NOT_IN_VOICE", "that member is not in a voice channel"),
        }
    }

    /// Moves another member from their current voice channel to another voice channel. Admins and
    /// Owners only, and Admins cannot move Owners.
    pub(super) async fn move_voice_user(&self, req: MoveVoiceUserRequest) -> Reply {
        let actor = self.user;
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        if !is_admin_or_owner(role) {
            warn!(user_id = %actor.id, target_user_id = %req.user_id, "non-admin attempted to move member in voice");
            return error_payload(
                "FORBIDDEN",
                "only admins and owners can move people between voice channels",
            );
        }
        if req.user_id == actor.id {
            return error_payload(
                "INVALID_ARGUMENT",
                "join the channel instead of moving yourself",
            );
        }
        let target = match self.state.db.find_user_by_id(&req.user_id).await {
            Ok(Some(target)) => target,
            Ok(None) => return error_payload("NOT_FOUND", "no such member"),
            Err(e) => return db_err_payload(&actor.id, "move voice user", e),
        };
        // Roles are numbered by rank: Member < Admin < Owner.
        if (target.role as i32) > (role as i32) {
            warn!(user_id = %actor.id, target_user_id = %target.id, "admin attempted to move an owner in voice");
            return error_payload(
                "FORBIDDEN",
                "admins cannot move owners between voice channels",
            );
        }
        let ch = match self
            .state
            .db
            .find_channel_by_id(&req.target_channel_id)
            .await
        {
            Ok(Some(ch)) if ch.kind == ChannelKind::ChannelVoice => ch,
            Ok(Some(_)) => {
                warn!(user_id = %actor.id, target_channel_id = %req.target_channel_id, "attempted to move member to non-voice channel");
                return error_payload("INVALID_ARGUMENT", "target channel is not a voice channel");
            }
            Ok(None) => {
                warn!(user_id = %actor.id, target_channel_id = %req.target_channel_id, "attempted to move member to unknown channel");
                return error_payload("NOT_FOUND", "voice channel does not exist");
            }
            Err(e) => return db_err_payload(&actor.id, "move voice user", e),
        };
        match self
            .state
            .sfu
            .move_voice_user(&target.id, &ch.id, &actor.id)
            .await
        {
            Some(from_channel_id) => {
                info!(
                    user_id = %actor.id,
                    target_user_id = %target.id,
                    %from_channel_id,
                    target_channel_id = %ch.id,
                    "moved member between voice channels"
                );
                Reply::MoveVoiceUser(MoveVoiceUserResponse {})
            }
            None => error_payload("NOT_IN_VOICE", "that member is not in a voice channel"),
        }
    }

    pub(super) async fn set_voice_state(&self, req: SetVoiceStateRequest) -> Reply {
        match self
            .state
            .sfu
            .set_voice_state(
                &self.user.id,
                self.connection_id,
                req.self_muted,
                req.self_deafened,
            )
            .await
        {
            Some(_) => Reply::SetVoiceState(SetVoiceStateResponse {}),
            None => error_payload("NOT_IN_VOICE", "user is not in a voice channel"),
        }
    }

    pub(super) async fn start_video_stream(&self, req: StartVideoStreamRequest) -> Reply {
        let kind =
            VideoStreamKind::try_from(req.kind).unwrap_or(VideoStreamKind::VideoStreamScreen);
        let codec = VideoCodec::try_from(req.codec).unwrap_or(VideoCodec::H264);
        let params = StartVideoStreamParams {
            kind,
            codec,
            width: req.width,
            height: req.height,
            fps_num: req.fps_num,
            chroma_444: req.chroma_444,
            with_audio: req.with_audio,
        };
        match self
            .state
            .sfu
            .start_video_stream(&self.user.id, self.connection_id, params)
            .await
        {
            Ok(stream) => Reply::StartVideoStream(StartVideoStreamResponse {
                stream: Some(stream),
            }),
            Err(e) => sfu_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn stop_video_stream(&self, req: StopVideoStreamRequest) -> Reply {
        match self
            .state
            .sfu
            .stop_video_stream(&self.user.id, self.connection_id, req.video_track_id)
            .await
        {
            Ok(()) => Reply::StopVideoStream(StopVideoStreamResponse {}),
            Err(e) => sfu_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn subscribe_video(&self, req: SubscribeVideoRequest) -> Reply {
        match self
            .state
            .sfu
            .subscribe_video(
                &self.user.id,
                self.connection_id,
                req.video_track_id,
                req.include_audio,
            )
            .await
        {
            Ok(stream) => Reply::SubscribeVideo(SubscribeVideoResponse {
                stream: Some(stream),
            }),
            Err(e) => sfu_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn unsubscribe_video(&self, req: UnsubscribeVideoRequest) -> Reply {
        match self
            .state
            .sfu
            .unsubscribe_video(&self.user.id, self.connection_id, req.video_track_id)
            .await
        {
            Ok(()) => Reply::UnsubscribeVideo(UnsubscribeVideoResponse {}),
            Err(e) => sfu_err_payload(&self.user.id, e),
        }
    }

    /// Asks the publisher of a video track for a keyframe. Gets no reply.
    pub(super) async fn request_keyframe(&self, req: RequestKeyframe) {
        let _ = self
            .state
            .sfu
            .request_keyframe(&self.user.id, self.connection_id, req.track_id)
            .await;
    }
}

fn sfu_err_payload(user_id: &str, err: SfuError) -> Reply {
    match err {
        SfuError::NotInVoice => error_payload("NOT_IN_VOICE", err.to_string()),
        SfuError::StreamNotFound => error_payload("NOT_FOUND", err.to_string()),
        SfuError::NotStreamOwner => {
            warn!(%user_id, "refused unauthorized video stream stop");
            error_payload("FORBIDDEN", err.to_string())
        }
        SfuError::InvalidParams(_) => error_payload("INVALID_ARGUMENT", err.to_string()),
        // The SFU logs the refusal with the rates behind it.
        SfuError::EgressLimitReached => error_payload("EGRESS_LIMIT", err.to_string()),
    }
}
