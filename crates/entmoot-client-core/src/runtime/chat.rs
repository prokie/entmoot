//! Chat sync and search, channel management, invites, moderation, and attachment actions.

use std::path::PathBuf;

use entmoot_audio::SoundEffect;
use entmoot_proto::blob::BlobHash;
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ChannelKind, ChatEvent, NewAttachment, Role, chat_event};
use tracing::{error, warn};

use crate::attachments::UploadId;
use crate::client::{ChannelChanges, ClientError, MessagePage};
use crate::mention;

use super::connection::Slot;
use super::{ActorState, ClientUpdate};

impl ActorState {
    pub(super) async fn handle_viewed_chat_event(&self, ev: ChatEvent) {
        let self_id = self
            .servers
            .viewed
            .as_ref()
            .map(|c| c.session.self_user().id.as_str());
        if let Some(chat_event::Event::MessageCreated(msg)) = &ev.event
            && let Some(self_id) = self_id
            && msg.author_id != self_id
        {
            self.play_sound(if mention::mentions(&msg.content, self_id) {
                SoundEffect::Mention
            } else {
                SoundEffect::MessageReceived
            });
        }
        self.update_tx.emit(ClientUpdate::ChatEvent(ev)).await;
    }

    pub(super) async fn create_invite(&mut self, role: Role, max_uses: u32, expires_in_secs: u64) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn
            .session
            .create_invite(role, max_uses, expires_in_secs)
            .await
        {
            Ok(resp) => {
                if let Some(uri) = build_invite_uri(
                    &resp.public_host,
                    resp.public_port,
                    &conn.host,
                    conn.port,
                    conn.pinned_fingerprint,
                    resp.code,
                ) {
                    self.update_tx
                        .emit(ClientUpdate::InviteCreated { uri })
                        .await;
                }
            }
            Err(e) => {
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Create invite failed: {e}")))
                    .await;
            }
        }
    }

    pub(super) async fn create_channel(
        &mut self,
        name: String,
        kind: ChannelKind,
        bitrate_cap_kbps: u32,
    ) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        // The server pushes the new channel list to everyone, us included.
        match conn
            .session
            .create_channel(name, kind, bitrate_cap_kbps)
            .await
        {
            Ok(channel) => {
                self.update_tx
                    .emit(ClientUpdate::ChannelCreated(channel))
                    .await;
            }
            Err(e) => {
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Create channel failed: {e}")))
                    .await;
            }
        }
    }

    pub(super) async fn update_channel(&mut self, channel_id: String, changes: ChannelChanges) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.update_channel(channel_id, changes).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Change channel failed: {e}")))
                .await;
        }
    }

    pub(super) async fn kick_from_voice(&mut self, user_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.kick_from_voice(user_id).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Kick from voice failed: {e}")))
                .await;
        }
    }

    pub(super) async fn move_voice_user(&mut self, user_id: String, target_channel_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn
            .session
            .move_voice_user(user_id, target_channel_id)
            .await
        {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Move voice user failed: {e}")))
                .await;
        }
    }

    pub(super) async fn delete_channel(&mut self, channel_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.delete_channel(channel_id).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Delete channel failed: {e}")))
                .await;
        }
    }

    pub(super) async fn refresh_state(&mut self) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        let channels = conn.session.list_channels().await;
        let users = conn.session.list_users().await;
        if let Ok(channels) = channels {
            self.apply_channels_updated(Slot::Viewed, channels).await;
        }
        if let Ok(users) = users {
            self.update_tx.emit(ClientUpdate::UsersUpdated(users)).await;
        }
    }

    pub(super) async fn load_messages(
        &mut self,
        channel_id: String,
        page: MessagePage,
        limit: u32,
    ) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        let result = conn
            .session
            .list_messages(&channel_id, page.clone(), limit)
            .await
            .map_err(|e| e.to_string());
        self.update_tx
            .emit(ClientUpdate::MessagesLoaded {
                channel_id,
                page,
                result,
            })
            .await;
    }

    pub(super) async fn search_messages(
        &mut self,
        query: String,
        before_message_id: Option<String>,
        limit: u32,
    ) {
        let result = match self.servers.viewed.as_mut() {
            Some(conn) => conn
                .session
                .search_messages(&query, before_message_id.clone(), limit)
                .await
                .map_err(search_error),
            None => Err("Not connected to the server.".to_string()),
        };
        self.update_tx
            .emit(ClientUpdate::MessageSearchFinished {
                query,
                before_message_id,
                result,
            })
            .await;
    }

    pub(super) async fn send_message(
        &mut self,
        channel_id: String,
        content: String,
        reply_to_id: Option<String>,
        attachments: Vec<NewAttachment>,
    ) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn
            .session
            .send_message_with_attachments(channel_id, content, reply_to_id, attachments)
            .await
        {
            Ok(_) => self.play_sound(SoundEffect::MessageSent),
            Err(e) => {
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Send message failed: {e}")))
                    .await;
            }
        }
    }

    pub(super) fn attach_files(&mut self, channel_id: &str, paths: Vec<PathBuf>) {
        if let Some(conn) = self.servers.viewed.as_mut() {
            conn.attachments.upload_files(channel_id, paths);
        }
    }

    pub(super) fn attach_clipboard(&mut self, channel_id: &str) {
        if let Some(conn) = self.servers.viewed.as_mut() {
            conn.attachments.upload_clipboard(channel_id);
        }
    }

    pub(super) fn cancel_upload(&mut self, upload_id: UploadId) {
        if let Some(conn) = self.servers.viewed.as_mut() {
            conn.attachments.cancel_upload(upload_id);
        }
    }

    pub(super) fn load_image(&mut self, hash: BlobHash) {
        if let Some(conn) = self.servers.viewed.as_mut() {
            conn.attachments.load_image(hash);
        }
    }

    pub(super) fn save_attachment(&mut self, attachment_id: String, hash: BlobHash, dest: PathBuf) {
        if let Some(conn) = self.servers.viewed.as_mut() {
            conn.attachments.save(attachment_id, hash, dest);
        }
    }

    pub(super) async fn edit_message(&mut self, message_id: String, content: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.edit_message(message_id, content).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Edit message failed: {e}")))
                .await;
        }
    }

    pub(super) async fn delete_message(&mut self, message_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.delete_message(message_id).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Delete message failed: {e}")))
                .await;
        }
    }

    pub(super) async fn toggle_reaction(&mut self, message_id: String, emoji: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.toggle_reaction(message_id, emoji).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Toggle reaction failed: {e}")))
                .await;
        }
    }

    pub(super) async fn mark_read(&mut self, channel_id: String, last_read_message_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn
            .session
            .mark_read(channel_id.clone(), last_read_message_id.clone())
            .await
        {
            Ok(()) => conn.track_read(channel_id, last_read_message_id),
            Err(e) => warn!(error = %e, "failed to update channel read state"),
        }
    }
}

/// Host and port to put in an invite: the server's configured public address, unless it is
/// unset or loopback (the default `public_host`), in which case the address this client used.
///
/// A server owner usually connects through `127.0.0.1`, which is useless to anyone else, while
/// a member connecting from outside knows a working address even if the owner never set one.
pub(super) fn invite_address(
    public_host: &str,
    public_port: u32,
    connected_host: &str,
    connected_port: u16,
) -> (String, u16) {
    let host = public_host.trim();
    let unusable = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified());
    match u16::try_from(public_port) {
        Ok(port) if port != 0 && !unusable => (host.to_string(), port),
        _ => (connected_host.to_string(), connected_port),
    }
}

/// Builds an [`InviteUri`] using `invite_address`, falling back to `connected_host:connected_port`
/// if the server's advertised `public_host` is not a valid URI host.
pub(super) fn build_invite_uri(
    public_host: &str,
    public_port: u32,
    connected_host: &str,
    connected_port: u16,
    fingerprint: Option<CertFingerprint>,
    invite_code: String,
) -> Option<InviteUri> {
    let (host, port) = invite_address(public_host, public_port, connected_host, connected_port);
    match InviteUri::try_new(host, port, fingerprint, Some(invite_code.clone())) {
        Ok(uri) => Some(uri),
        Err(e) => {
            warn!(error = %e, "server advertised invalid public_host; falling back to connected address");
            match InviteUri::try_new(
                connected_host,
                connected_port,
                fingerprint,
                Some(invite_code),
            ) {
                Ok(uri) => Some(uri),
                Err(e2) => {
                    error!(error = %e2, "connected server address cannot form an InviteUri");
                    None
                }
            }
        }
    }
}

/// Why a search failed, to show the user.
fn search_error(error: ClientError) -> String {
    match error {
        ClientError::ServerRejected { code, message }
            if code == "INVALID_ARGUMENT" && message == "empty request payload" =>
        {
            // It doesn't know the request, so to it the envelope has nothing in it.
            "This server is too old to search messages.".to_string()
        }
        ClientError::ServerRejected { message, .. } => message,
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{invite_address, search_error};
    use crate::client::ClientError;

    #[test]
    fn searching_a_server_without_search_says_so() {
        let rejected = |message: &str| {
            search_error(ClientError::ServerRejected {
                code: "INVALID_ARGUMENT".into(),
                message: message.into(),
            })
        };
        // What servers answer to a request they don't know.
        assert_eq!(
            rejected("empty request payload"),
            "This server is too old to search messages."
        );
        assert_eq!(rejected("search is too long"), "search is too long");
    }

    #[test]
    fn invite_address_prefers_configured_public_host() {
        assert_eq!(
            invite_address("voice.example.org", 4433, "127.0.0.1", 4433),
            ("voice.example.org".to_string(), 4433)
        );
        assert_eq!(
            invite_address("203.0.113.7", 5000, "127.0.0.1", 4433),
            ("203.0.113.7".to_string(), 5000)
        );
    }

    #[test]
    fn invite_address_falls_back_to_connected_address_when_unconfigured() {
        for host in ["", "127.0.0.1", "localhost", "::1", "[::1]", "0.0.0.0"] {
            assert_eq!(
                invite_address(host, 4433, "198.51.100.2", 4433),
                ("198.51.100.2".to_string(), 4433),
                "public_host {host:?}"
            );
        }
        // Servers that predate the fields send no port.
        assert_eq!(
            invite_address("voice.example.org", 0, "198.51.100.2", 4433),
            ("198.51.100.2".to_string(), 4433)
        );
    }
}
