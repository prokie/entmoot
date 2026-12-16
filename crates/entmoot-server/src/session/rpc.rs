//! Control RPCs: the requests a client sends on its control stream, each answered by one reply.

mod channels;
mod chat;
mod media;
mod members;
mod moderation;
mod soundboard;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
    /// The client's user left the server or was removed from it; any reply saying so is
    /// queued.
    LeftServer,
}

/// One authenticated connection, as the requests on it see it.
pub(super) struct RpcCtx<'a> {
    /// Primary QUIC connection for this session (used for server-side path telemetry).
    pub(super) conn: &'a quinn::Connection,
    /// The control stream writer.
    pub(super) outbound_tx: &'a mpsc::Sender<ServerEnvelope>,
    pub(super) voice_ev_tx: &'a mpsc::Sender<VoiceRoomEvent>,
    pub(super) video_tx: &'a mpsc::Sender<ViewerVideoMessage>,
    pub(super) sink: &'a Arc<dyn DatagramSink>,
    pub(super) connection_id: u64,
    /// The user as they authenticated. Their role may have changed since: see
    /// [`RpcCtx::current_role`].
    pub(super) user: &'a UserRow,
    /// Set once the user stops being a member, on this connection or another.
    pub(super) membership_ended: &'a AtomicBool,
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
        if ctx.membership_ended.load(Ordering::Relaxed) {
            // Removed or left elsewhere: nothing more is done for them while the connection
            // closes.
            return Ok(SessionEnd::LeftServer);
        }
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
            Request::Ping(ping) => {
                let path = self.conn.stats().path;
                Reply::Pong(Pong {
                    client_time_us: ping.client_time_us,
                    server_time_us: unix_now_us(),
                    server_sent_packets: path.sent_packets,
                    server_lost_packets: path.lost_packets,
                })
            }

            Request::ListChannels(_) => self.list_channels().await,
            Request::CreateChannel(req) => self.create_channel(req).await,
            Request::UpdateChannel(req) => self.update_channel(req).await,
            Request::DeleteChannel(req) => self.delete_channel(req).await,

            Request::ListUsers(_) => self.list_users().await,
            Request::SetDisplayName(req) => self.set_display_name(req).await,
            Request::SetAvatar(req) => self.set_avatar(req).await,
            Request::SetServerAvatar(req) => self.set_server_avatar(req).await,
            Request::CreateInvite(req) => self.create_invite(req).await,
            Request::LeaveServer(_) => self.leave_server().await,
            Request::RemoveMember(req) => self.remove_member(req).await,
            Request::SetMemberRole(req) => self.set_member_role(req).await,
            Request::ListInvites(_) => self.list_invites().await,
            Request::RevokeInvite(req) => self.revoke_invite(req).await,
            Request::ListBans(_) => self.list_bans().await,
            Request::Unban(req) => self.unban(req).await,

            Request::SendMessage(req) => self.send_message(req).await,
            Request::ListMessages(req) => self.list_messages(req).await,
            Request::SearchMessages(req) => self.search_messages(req).await,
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

            Request::CreateSoundboardSound(req) => self.create_soundboard_sound(req).await,
            Request::RenameSoundboardSound(req) => self.rename_soundboard_sound(req).await,
            Request::SetSoundboardSoundEmoji(req) => self.set_soundboard_sound_emoji(req).await,
            Request::DeleteSoundboardSound(req) => self.delete_soundboard_sound(req).await,
            Request::PlaySoundboardSound(req) => self.play_soundboard_sound(req).await,
        };
        Some(reply)
    }

    /// The caller's role now, which an Admin or Owner may have changed since they
    /// authenticated. Errs with the reply to send when they are no longer a member or the
    /// database failed.
    async fn current_role(&self) -> Result<Role, Box<Reply>> {
        match self.state.db.find_user_by_id(&self.user.id).await {
            Ok(Some(user)) => Ok(user.role),
            Ok(None) => Err(Box::new(error_payload(
                "FORBIDDEN",
                "you are no longer a member of this server",
            ))),
            Err(e) => Err(Box::new(db_err_payload(&self.user.id, "read role", e))),
        }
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
