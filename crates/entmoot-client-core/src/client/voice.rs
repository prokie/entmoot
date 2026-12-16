//! Voice room and video stream signaling RPCs on [`ClientSession`].

use entmoot_net::framing::write_proto;
use entmoot_proto::wire::{
    ClientEnvelope, JoinVoiceRequest, JoinVoiceResponse, KickFromVoiceRequest, LeaveVoiceRequest,
    MoveVoiceUserRequest, RequestKeyframe, SetVoiceStateRequest, StartVideoStreamRequest,
    StopVideoStreamRequest, SubscribeVideoRequest, UnsubscribeVideoRequest, VideoStreamInfo,
    client_envelope, server_envelope,
};

use super::{ClientError, ClientSession};

impl ClientSession {
    /// Joins a voice channel and receives the SFU-assigned `voice_track_id` and participant list.
    pub async fn join_voice(
        &mut self,
        channel_id: impl Into<String>,
        self_muted: bool,
        self_deafened: bool,
    ) -> Result<JoinVoiceResponse, ClientError> {
        match self
            .request(client_envelope::Payload::JoinVoice(JoinVoiceRequest {
                channel_id: channel_id.into(),
                self_muted,
                self_deafened,
            }))
            .await?
        {
            server_envelope::Payload::JoinVoice(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected JoinVoiceResponse, got {other:?}"
            ))),
        }
    }

    /// Leaves the currently joined voice channel.
    pub async fn leave_voice(&mut self) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::LeaveVoice(LeaveVoiceRequest {}))
            .await?
        {
            server_envelope::Payload::LeaveVoice(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected LeaveVoiceResponse, got {other:?}"
            ))),
        }
    }

    /// Removes `user_id` from the voice channel they are in (requires Admin or Owner role;
    /// Admins cannot remove Owners).
    pub async fn kick_from_voice(&mut self, user_id: impl Into<String>) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::KickFromVoice(
                KickFromVoiceRequest {
                    user_id: user_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::KickFromVoice(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected KickFromVoiceResponse, got {other:?}"
            ))),
        }
    }

    /// Moves `user_id` from their current voice channel to `target_channel_id` (requires Admin or
    /// Owner role; Admins cannot move Owners).
    pub async fn move_voice_user(
        &mut self,
        user_id: impl Into<String>,
        target_channel_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::MoveVoiceUser(
                MoveVoiceUserRequest {
                    user_id: user_id.into(),
                    target_channel_id: target_channel_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::MoveVoiceUser(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected MoveVoiceUserResponse, got {other:?}"
            ))),
        }
    }

    /// Updates self-mute and self-deafen state in the active voice channel.
    pub async fn set_voice_state(
        &mut self,
        self_muted: bool,
        self_deafened: bool,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::SetVoiceState(
                SetVoiceStateRequest {
                    self_muted,
                    self_deafened,
                },
            ))
            .await?
        {
            server_envelope::Payload::SetVoiceState(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetVoiceStateResponse, got {other:?}"
            ))),
        }
    }

    /// Publishes a screen-share or webcam video stream in the currently joined voice channel.
    pub async fn start_video_stream(
        &mut self,
        req: StartVideoStreamRequest,
    ) -> Result<VideoStreamInfo, ClientError> {
        match self
            .request(client_envelope::Payload::StartVideoStream(req))
            .await?
        {
            server_envelope::Payload::StartVideoStream(resp) => resp.stream.ok_or_else(|| {
                ClientError::UnexpectedResponse("StartVideoStreamResponse missing stream".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected StartVideoStreamResponse, got {other:?}"
            ))),
        }
    }

    /// Stops a previously published video stream owned by this session.
    pub async fn stop_video_stream(&mut self, video_track_id: u32) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::StopVideoStream(
                StopVideoStreamRequest { video_track_id },
            ))
            .await?
        {
            server_envelope::Payload::StopVideoStream(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected StopVideoStreamResponse, got {other:?}"
            ))),
        }
    }

    /// Opts in to watching an active video stream (and optionally its paired screen/game audio).
    /// Calling it again with another `include_audio` only starts or stops that audio.
    pub async fn subscribe_video(
        &mut self,
        video_track_id: u32,
        include_audio: bool,
    ) -> Result<VideoStreamInfo, ClientError> {
        match self
            .request(client_envelope::Payload::SubscribeVideo(
                SubscribeVideoRequest {
                    video_track_id,
                    include_audio,
                },
            ))
            .await?
        {
            server_envelope::Payload::SubscribeVideo(resp) => resp.stream.ok_or_else(|| {
                ClientError::UnexpectedResponse("SubscribeVideoResponse missing stream".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SubscribeVideoResponse, got {other:?}"
            ))),
        }
    }

    /// Unsubscribes from watching a video stream.
    pub async fn unsubscribe_video(&mut self, video_track_id: u32) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::UnsubscribeVideo(
                UnsubscribeVideoRequest { video_track_id },
            ))
            .await?
        {
            server_envelope::Payload::UnsubscribeVideo(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected UnsubscribeVideoResponse, got {other:?}"
            ))),
        }
    }

    /// Sends a Picture Loss Indication (PLI) asking the publisher of `track_id` for an immediate
    /// IDR keyframe.
    pub async fn request_keyframe(&mut self, track_id: u32) -> Result<(), ClientError> {
        write_proto(
            &mut self.send,
            &ClientEnvelope {
                request_id: 0,
                payload: Some(client_envelope::Payload::RequestKeyframe(RequestKeyframe {
                    track_id,
                })),
            },
        )
        .await?;
        Ok(())
    }
}
