//! Control RPCs: the requests a client sends on its control stream, each answered by one reply.

mod channels;
mod chat;
mod media;
mod members;

use std::sync::Arc;

use entmoot_net::framing::{FramingError, read_proto};
use entmoot_proto::wire::client_envelope::Payload as Request;
use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    ClientCapabilities, ClientEnvelope, ErrorResponse, Pong, Role, ServerEnvelope, VoiceRoomEvent,
};
use entmoot_sfu::{DatagramSink, ViewerVideoMessage};
use tokio::sync::mpsc;
use tracing::warn;

use super::ServerState;
use crate::db::{UserRow, unix_now_us};

/// How a control stream ended, other than by an error.
pub(super) enum SessionEnd {
    /// The client finished the stream or the connection is going away.
    Closed,
    /// The client left the server, and the reply saying so is queued.
    LeftServer,
}

/// One authenticated connection, as the requests on it see it.
pub(super) struct RpcCtx<'a> {
    /// The control stream writer.
    pub(super) outbound_tx: &'a mpsc::Sender<ServerEnvelope>,
    pub(super) voice_ev_tx: &'a mpsc::Sender<VoiceRoomEvent>,
    pub(super) video_tx: &'a mpsc::Sender<ViewerVideoMessage>,
    pub(super) sink: &'a Arc<dyn DatagramSink>,
    pub(super) connection_id: u64,
    pub(super) user: &'a UserRow,
    pub(super) capabilities: Option<&'a ClientCapabilities>,
    pub(super) state: &'a ServerState,
}

/// Answers the requests on the control stream `recv` until it ends.
pub(super) async fn control_loop(
    recv: &mut quinn::RecvStream,
    ctx: &RpcCtx<'_>,
) -> Result<SessionEnd, FramingError> {
    loop {
        let envelope: ClientEnvelope = match read_proto(recv).await {
            Ok(env) => env,
            Err(FramingError::UnexpectedEof) => return Ok(SessionEnd::Closed),
            Err(e) => return Err(e),
        };
        let reply_to = envelope.request_id;
        let Some(reply) = ctx.handle(envelope.payload).await else {
            continue;
        };
        let left_server = matches!(reply, Reply::LeaveServer(_));
        let envelope = ServerEnvelope {
            reply_to,
            payload: Some(reply),
        };
        if ctx.outbound_tx.send(envelope).await.is_err() {
            return Ok(SessionEnd::Closed);
        }
        if left_server {
            return Ok(SessionEnd::LeftServer);
        }
    }
}

impl RpcCtx<'_> {
    /// The reply to `request`, or `None` for a request that gets none.
    async fn handle(&self, request: Option<Request>) -> Option<Reply> {
        let Some(request) = request else {
            return Some(error_payload("INVALID_ARGUMENT", "empty request payload"));
        };
        let reply = match request {
            Request::Ping(ping) => Reply::Pong(Pong {
                client_time_us: ping.client_time_us,
                server_time_us: unix_now_us(),
            }),

            Request::ListChannels(_) => self.list_channels().await,
            Request::CreateChannel(req) => self.create_channel(req).await,
            Request::UpdateChannel(req) => self.update_channel(req).await,
            Request::DeleteChannel(req) => self.delete_channel(req).await,

            Request::ListUsers(_) => self.list_users().await,
            Request::SetAvatar(req) => self.set_avatar(req).await,
            Request::CreateInvite(req) => self.create_invite(req).await,
            Request::LeaveServer(_) => self.leave_server().await,

            Request::SendMessage(req) => self.send_message(req).await,
            Request::ListMessages(req) => self.list_messages(req).await,
            Request::EditMessage(req) => self.edit_message(req).await,
            Request::DeleteMessage(req) => self.delete_message(req).await,
            Request::ToggleReaction(req) => self.toggle_reaction(req).await,
            Request::MarkRead(req) => self.mark_read(req).await,

            Request::JoinVoice(req) => self.join_voice(req).await,
            Request::LeaveVoice(_) => self.leave_voice().await,
            Request::SetVoiceState(req) => self.set_voice_state(req).await,
            Request::KickFromVoice(req) => self.kick_from_voice(req).await,
            Request::MoveVoiceUser(req) => self.move_voice_user(req).await,
            Request::StartVideoStream(req) => self.start_video_stream(req).await,
            Request::StopVideoStream(req) => self.stop_video_stream(req).await,
            Request::SubscribeVideo(req) => self.subscribe_video(req).await,
            Request::UnsubscribeVideo(req) => self.unsubscribe_video(req).await,
            Request::RequestKeyframe(req) => {
                self.request_keyframe(req).await;
                return None;
            }
        };
        Some(reply)
    }
}

fn error_payload(code: &str, message: impl Into<String>) -> Reply {
    Reply::Error(ErrorResponse {
        code: code.to_string(),
        message: message.into(),
    })
}

/// Logs a failed database query behind `request` and answers with a generic error, so the
/// client never sees SQLite's messages.
fn db_err_payload(user_id: &str, request: &'static str, err: impl std::fmt::Display) -> Reply {
    warn!(%user_id, request, error = %err, "database query failed");
    error_payload("INTERNAL", "internal database error")
}

fn is_admin_or_owner(role: Role) -> bool {
    matches!(role, Role::Admin | Role::Owner)
}
