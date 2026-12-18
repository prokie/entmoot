//! Message dispatch and state transitions for [`crate::EntmootApp`].
//!
//! - [`self`] — top-level [`EntmootApp::update`], window/keyboard/navigation/server/channel
//!   dispatch.
//! - [`chat`] — text channel selection, composer, mentions, attachments, image viewer, and
//!   Markdown parsing outcomes.
//! - [`media`] — voice channels, Push-to-Talk, audio/stream settings, Share Screen dialog,
//!   webcams, and video stage/popout/fullscreen controls.
//! - [`search`] — searching messages, and showing the ones found in their channels.
//! - [`core`] — [`entmoot_client_core::ClientUpdate`] handling from the background core actor.

mod chat;
mod core;
mod media;
mod search;

use std::sync::atomic::Ordering;

use entmoot_client_core::{
    ChannelChanges, ClientCommand, SUPPORTED_CLIP_EXTENSIONS, SavedInputMode,
};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::is_valid_soundboard_name;
use entmoot_proto::wire::{ChannelKind, Role};
use iced::keyboard::{self, Key};
use iced::widget::operation;
use iced::widget::scrollable::RelativeOffset;
use iced::{Task, clipboard, window};

use crate::channel_dialog::{ChannelDialog, ChannelDialogMsg, DialogOutcome};
use crate::channel_drag::ChannelDrag;
use crate::chat::ChatSelection;
use crate::mentions;
use crate::message::{ActiveStage, Message, ServerSettingsPage};
use crate::state::{
    ConfirmRemoval, ConnectedServerState, DEFAULT_INVITE_EXPIRY_SECS, EntmootApp, VoiceUserDrag,
};
use crate::tray::TrayEvent;
use crate::{
    CHANNEL_NAME_INPUT_ID, CLIP_RENAME_INPUT_ID, COMPOSER_INPUT_ID, EMOJI_GRID_ID, EMOJI_SEARCH_ID,
    RESTART_AFTER_EXIT,
};

impl EntmootApp {
    /// Applies one [`Message`] and reconciles video-stage layout, fullscreen, and popout state.
    pub(crate) fn update(&mut self, message: Message) -> Task<Message> {
        let mut tasks = vec![self.handle_message(message)];
        self.close_hidden_emoji_picker();
        let active_tracks = self.active_video_tracks();
        self.video_stage.reconcile(&active_tracks);
        let viewing_voice_stage = self.connected.as_ref().is_some_and(|c| {
            c.active_voice_channel.is_some()
                && c.active_stage == ActiveStage::VoiceStage
                && c.server_settings.is_none()
        }) && self.settings_page.is_none()
            && !self.show_join_panel;
        if !self.show_stream_info
            || self.fullscreen.is_some()
            || (self.popout_window.is_none() && !viewing_voice_stage)
        {
            self.video_stage.unpin_stats();
        }

        // The stream can end, or the connection drop, while it is fullscreen.
        if let Some(fs) = self.fullscreen
            && !active_tracks.iter().any(|(id, _)| *id == fs.track_id)
        {
            tasks.push(self.exit_stream_fullscreen());
        }
        // Close an empty popout automatically when all video tiles end or voice is left.
        if self.popout_window.is_some() && active_tracks.is_empty() {
            tasks.push(self.close_popout_window());
        }
        Task::batch(tasks)
    }

    pub(crate) fn handle_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ActorReady(tx) => {
                if self.shutting_down {
                    drop(tx);
                } else {
                    self.cmd_tx = Some(tx);
                }
            }
            Message::ActorStopped => {
                if self.shutting_down {
                    tracing::info!("client actor stopped; exiting");
                    return iced::exit();
                }
            }
            Message::ShutdownTimedOut => {
                if self.shutting_down {
                    tracing::warn!("shutdown timed out waiting for client actor; forcing exit");
                    return iced::exit();
                }
            }
            Message::CoreUpdate(update) => {
                if self.shutting_down {
                    return Task::none();
                }
                return self.apply_core_update(*update);
            }
            Message::KeyboardEvent(ev) => return self.handle_keyboard_event(ev),
            Message::WindowClosed(id) => return self.handle_window_closed(id),
            Message::WindowCloseRequested(id) => return self.handle_window_close_requested(id),
            Message::Tray(event) => return self.handle_tray_event(event),
            Message::ShowJoinView => {
                self.show_join_panel = true;
                self.offline_server = None;
                self.close_all_settings();
            }
            Message::ToggleSettings(page) => {
                if self.settings_page == Some(page) {
                    self.close_settings();
                } else {
                    self.show_settings_page(page);
                }
            }
            Message::ShowSettingsPage(page) => self.show_settings_page(page),
            Message::CloseSettings => self.close_settings(),
            Message::DisplayNameChanged(v) => {
                self.display_name_input = v;
            }
            Message::SaveDisplayName => {
                if self.display_name_savable() {
                    self.send_cmd(ClientCommand::SetDisplayName(
                        self.display_name_input.trim().to_string(),
                    ));
                }
            }
            Message::PickAvatar => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose your avatar")
                        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
                        .pick_file(),
                    |file| Message::AvatarPicked(file.map(|f| f.path().to_path_buf())),
                );
            }
            Message::AvatarPicked(path) => {
                if let Some(path) = path {
                    self.send_cmd(ClientCommand::SetAvatar { path: Some(path) });
                }
            }
            Message::RemoveAvatar => self.send_cmd(ClientCommand::SetAvatar { path: None }),
            Message::PickServerAvatar => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose server avatar")
                        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
                        .pick_file(),
                    |file| Message::ServerAvatarPicked(file.map(|f| f.path().to_path_buf())),
                );
            }
            Message::ServerAvatarPicked(path) => {
                if let Some(path) = path {
                    self.send_cmd(ClientCommand::SetServerAvatar { path: Some(path) });
                }
            }
            Message::RemoveServerAvatar => {
                self.send_cmd(ClientCommand::SetServerAvatar { path: None });
            }
            Message::InviteUriChanged(v) => {
                self.invite_uri_input = v;
            }
            Message::ConnectSubmitted => {
                self.error_banner = None;
                self.status_toast = None;
                let trimmed = self.invite_uri_input.trim();
                match trimmed.parse::<InviteUri>() {
                    Ok(uri) => {
                        self.send_cmd(ClientCommand::Connect {
                            uri,
                            display_name: self.display_name_input.clone(),
                        });
                    }
                    Err(e) => {
                        self.error_banner = Some(format!("Invalid entmoot:// URI: {e}"));
                    }
                }
            }
            Message::ConnectSavedServer(idx) => {
                self.error_banner = None;
                self.status_toast = None;
                // Another server's settings never show this one's.
                self.close_all_settings();
                let Some(srv) = self.saved_servers.get(idx) else {
                    return Task::none();
                };
                let uri = match srv.to_reconnect_uri() {
                    Ok(uri) => uri,
                    Err(e) => {
                        self.error_banner = Some(format!("Invalid saved server address: {e}"));
                        return Task::none();
                    }
                };
                if let Some(conn) = self
                    .connected
                    .as_ref()
                    .filter(|c| c.host == srv.host && c.port == srv.port)
                {
                    // Connecting to a server the core is reconnecting to tries again at once,
                    // without waiting out its backoff.
                    let reconnecting = conn.reconnect_attempt.is_some();
                    self.show_connected_server();
                    self.mark_visible_channel_read();
                    if reconnecting {
                        self.send_cmd(ClientCommand::Connect {
                            uri,
                            display_name: self.display_name_input.clone(),
                        });
                    }
                    return Task::none();
                }
                if self.is_connected_to(srv) {
                    // The voice call's server, shown once the core switches back to it.
                    self.offline_server = None;
                } else {
                    // A server we are not connected to: its status card while we connect, and
                    // if that fails.
                    let key = (srv.host.clone(), srv.port);
                    self.show_join_panel = true;
                    self.offline_server = Some(key.clone());
                    self.connect_failures.remove(&key);
                    if !self.connecting.insert(key) {
                        // Already connecting: the click only shows its card.
                        return Task::none();
                    }
                }
                self.send_cmd(ClientCommand::Connect {
                    uri,
                    display_name: self.display_name_input.clone(),
                });
            }
            Message::CancelConnect { host, port } => {
                // The core answers with `ConnectCancelled`, leaving the server not connected.
                if self.connecting.contains(&(host.clone(), port)) {
                    self.send_cmd(ClientCommand::CancelConnect { host, port });
                }
            }
            Message::DisconnectPressed => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                    conn.server_settings = None;
                }
                self.send_cmd(ClientCommand::Disconnect);
            }
            Message::RetryReconnect => {
                // Connecting to a server the core is reconnecting to retries at once.
                if let Some(conn) = self
                    .connected
                    .as_ref()
                    .filter(|c| c.reconnect_attempt.is_some())
                    && let Some(srv) = self
                        .saved_servers
                        .iter()
                        .find(|s| s.host == conn.host && s.port == conn.port)
                {
                    let uri = match srv.to_reconnect_uri() {
                        Ok(uri) => uri,
                        Err(e) => {
                            self.error_banner = Some(format!("Invalid saved server address: {e}"));
                            return Task::none();
                        }
                    };
                    self.send_cmd(ClientCommand::Connect {
                        uri,
                        display_name: self.display_name_input.clone(),
                    });
                }
            }
            Message::ShowServerMenu(open) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = open;
                }
            }
            Message::ShowServerSettings(page) => self.show_server_settings(page),
            Message::CloseServerSettings => self.close_server_settings(),
            Message::ServerSettingsFilterChanged(filter) => {
                if let Some(settings) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.server_settings.as_mut())
                {
                    settings.filter = filter;
                }
            }
            Message::ShowLeaveServer(open) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                    conn.confirm_leave = open;
                }
            }
            Message::OpenParticipantMenu(menu) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = Some(menu);
                }
            }
            Message::CloseParticipantMenu => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = None;
                }
            }
            Message::ShowProfile(user_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = None;
                    conn.profile = user_id;
                }
            }
            Message::CopyMemberKey(key) => {
                self.show_toast("Key copied to clipboard");
                return clipboard::write(key);
            }
            Message::CopyServerAddress => {
                if let Some(conn) = self.connected.as_ref() {
                    let address = format!("{}:{}", conn.host, conn.port);
                    self.show_toast("Address copied to clipboard");
                    return clipboard::write(address);
                }
            }
            Message::CopyServerFingerprint => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                    let fingerprint = conn.fingerprint.to_colon_hex();
                    self.show_toast("Fingerprint copied to clipboard");
                    return clipboard::write(fingerprint);
                }
            }
            Message::KickFromVoice(user_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = None;
                    conn.profile = None;
                    if conn.can_kick_from_voice(&user_id) {
                        self.send_cmd(ClientCommand::KickFromVoice { user_id });
                    }
                }
            }
            Message::SetMemberRole { user_id, role } => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.assignable_roles(&user_id).contains(&role)
                {
                    // An Owner can do anything, to us too: one click is too easily a misclick.
                    if role == Role::Owner {
                        conn.confirm_owner = Some(user_id);
                    } else {
                        self.send_cmd(ClientCommand::SetMemberRole { user_id, role });
                    }
                }
            }
            Message::ConfirmMakeOwner => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(user_id) = conn.confirm_owner.take()
                    && conn.assignable_roles(&user_id).contains(&Role::Owner)
                {
                    self.send_cmd(ClientCommand::SetMemberRole {
                        user_id,
                        role: Role::Owner,
                    });
                }
            }
            Message::CancelMakeOwner => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.confirm_owner = None;
                }
            }
            Message::AskRemoveMember { user_id, ban } => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_member(&user_id)
                {
                    conn.participant_menu = None;
                    conn.profile = None;
                    conn.confirm_removal = Some(ConfirmRemoval { user_id, ban });
                }
            }
            Message::CancelRemoveMember => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.confirm_removal = None;
                }
            }
            Message::ConfirmRemoveMember => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(ConfirmRemoval { user_id, ban }) = conn.confirm_removal.take()
                    && conn.can_manage_member(&user_id)
                {
                    self.send_cmd(ClientCommand::RemoveMember { user_id, ban });
                }
            }
            Message::InviteExpiryPicked(secs) => {
                if let Some(settings) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.server_settings.as_mut())
                {
                    settings.invite_expiry_secs = secs;
                }
            }
            Message::CopyListedInvite(uri) => {
                self.show_toast("Invite URI copied to clipboard");
                return clipboard::write(uri);
            }
            Message::RevokeInvite(code) => self.send_cmd(ClientCommand::RevokeInvite { code }),
            Message::Unban(user_id) => self.send_cmd(ClientCommand::Unban { user_id }),
            Message::ConfirmLeaveServer => {
                if let Some(conn) = self.connected.as_mut()
                    && std::mem::take(&mut conn.confirm_leave)
                    && !conn.is_last_owner()
                {
                    self.send_cmd(ClientCommand::LeaveServer);
                }
            }
            Message::ShowRemoveSavedServer(idx) => {
                self.confirm_remove_saved = self
                    .saved_servers
                    .get(idx)
                    .filter(|srv| self.can_remove_saved(srv))
                    .cloned();
            }
            Message::CancelRemoveSavedServer => {
                self.confirm_remove_saved = None;
            }
            Message::ConfirmRemoveSavedServer => {
                if let Some(srv) = self.confirm_remove_saved.take()
                    && self.can_remove_saved(&srv)
                {
                    self.send_cmd(ClientCommand::RemoveSavedServer {
                        host: srv.host,
                        port: srv.port,
                    });
                }
            }
            Message::SelectTextChannel(id) => return self.select_text_channel(id),
            Message::ShowVoiceStage => {
                if let Some(conn) = self.background.as_mut() {
                    // Back to the call's server, on its stage.
                    conn.active_stage = ActiveStage::VoiceStage;
                    let (host, port) = (conn.host.clone(), conn.port);
                    if let Some(idx) = self
                        .saved_servers
                        .iter()
                        .position(|s| s.host == host && s.port == port)
                    {
                        return self.handle_message(Message::ConnectSavedServer(idx));
                    }
                } else if let Some(conn) = self.connected.as_mut()
                    && conn.active_voice_channel.is_some()
                {
                    conn.active_stage = ActiveStage::VoiceStage;
                    self.show_connected_server();
                    self.close_all_settings();
                }
            }
            Message::ToggleMembersDrawer => {
                if let Some(conn) = self.connected.as_mut() {
                    // The members make way for a search, and come back in its place.
                    conn.show_members = conn.close_search() || !conn.show_members;
                }
            }
            Message::ChatDraftChanged(value) => self.handle_chat_draft_changed(value),
            Message::ChatDraftPasted(value) => self.handle_chat_draft_pasted(value),
            Message::SendChat => return self.handle_send_chat(),
            Message::PickMention(user_id) => {
                if self
                    .connected
                    .as_mut()
                    .is_some_and(|conn| conn.pick_mention(&user_id))
                {
                    return operation::focus(COMPOSER_INPUT_ID);
                }
            }
            Message::MentionKey(key) => return self.handle_mention_key(key),
            Message::ArrowKey(arrow) => return self.handle_arrow_key(arrow),
            Message::EscapePressed { captured } => {
                if captured && self.close_image_viewer() {
                    return Task::none();
                }
                let refocus = if captured {
                    self.close_emoji_picker()
                } else {
                    Task::none()
                };
                if let Some(conn) = self.connected.as_mut() {
                    conn.mention_picker.dismissed = true;
                }
                return refocus;
            }
            Message::PickFiles => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Attach files")
                        .pick_files(),
                    |files| {
                        Message::AttachFiles(
                            files
                                .unwrap_or_default()
                                .iter()
                                .map(|f| f.path().to_path_buf())
                                .collect(),
                        )
                    },
                );
            }
            Message::AttachFiles(paths) => self.attach_files(paths),
            Message::PasteShortcut => self.handle_paste_shortcut(),
            Message::RemoveUpload(upload_id) => self.handle_remove_upload(upload_id),
            Message::FilesHovered(window_id) => {
                if window_id == self.main_window
                    && let Some(conn) = self.connected.as_mut()
                {
                    conn.files_hovering = true;
                }
            }
            Message::FilesHoveredLeft => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.files_hovering = false;
                }
            }
            Message::FileDropped(window_id, path) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.files_hovering = false;
                }
                if window_id == self.main_window {
                    self.attach_files(vec![path]);
                }
            }
            Message::OpenImageViewer(attachment) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.image_viewer = Some(*attachment);
                }
                self.sync_images();
            }
            Message::CloseImageViewer => {
                self.close_image_viewer();
            }
            Message::ToastTick(now) => {
                if self
                    .status_toast
                    .as_ref()
                    .is_some_and(|toast| toast.opacity(now) <= 0.0)
                {
                    self.status_toast = None;
                }
            }
            Message::AnimationTick(now) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.animation_now = now;
                }
            }
            Message::WindowFocusChanged(window_id, true) => {
                self.focused_windows.insert(window_id);
            }
            Message::WindowFocusChanged(window_id, false) => {
                self.focused_windows.remove(&window_id);
            }
            Message::SaveAttachment(attachment) => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Save file")
                        .set_file_name(&attachment.filename)
                        .save_file(),
                    move |file| {
                        Message::SaveTargetChosen(
                            attachment.clone(),
                            file.map(|f| f.path().to_path_buf()),
                        )
                    },
                );
            }
            Message::SaveTargetChosen(attachment, Some(dest)) => {
                self.handle_save_target_chosen(*attachment, dest);
            }
            Message::SaveTargetChosen(_, None) => {}
            Message::LoadOlderMessages => self.handle_load_adjacent_messages(false),
            Message::LoadNewerMessages => self.handle_load_adjacent_messages(true),
            Message::JumpToPresent => return self.jump_to_present(),
            Message::ScrollToJumpTarget => return search::scroll_to_jump_target(),
            Message::SearchShortcut(window_id) => return self.handle_search_shortcut(window_id),
            Message::OpenSearch => return self.open_search(),
            Message::CloseSearch => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.close_search();
                }
            }
            Message::SearchInputChanged(value) => {
                if let Some(search) = self.connected.as_mut().and_then(|c| c.search.as_mut()) {
                    search.input = value;
                }
            }
            Message::SubmitSearch => return self.handle_submit_search(),
            Message::LoadMoreSearchResults => self.handle_load_more_results(),
            Message::OpenSearchResult {
                channel_id,
                message_id,
            } => return self.show_text_channel(channel_id, Some(&message_id)),
            Message::StartReply {
                channel_id,
                message_id,
                author_name,
                snippet,
            } => self.handle_start_reply(channel_id, message_id, author_name, snippet),
            Message::CancelReply => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.replying_to = None;
                }
            }
            Message::StartEdit {
                message_id,
                content,
            } => self.handle_start_edit(message_id, content),
            Message::EditDraftChanged(value) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(edit) = conn.chat.editing.as_mut()
                {
                    edit.draft = value;
                }
            }
            Message::SubmitEdit => self.handle_submit_edit(),
            Message::CancelEdit => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.editing = None;
                }
            }
            Message::DeleteChat(message_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.message_menu = None;
                }
                self.send_cmd(ClientCommand::DeleteMessage { message_id });
            }
            Message::CopyMessageText(text) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.message_menu = None;
                }
                self.show_toast("Message copied to clipboard");
                return clipboard::write(text);
            }
            Message::CopySelection(text) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.message_menu = None;
                }
                self.show_toast("Selection copied to clipboard");
                return clipboard::write(text);
            }
            Message::ChatSelectionChanged { block, text } => {
                if let Some(conn) = self.connected.as_mut() {
                    match text.filter(|t| !t.is_empty()) {
                        Some(text) => {
                            conn.chat.selection = Some(ChatSelection { block, text });
                        }
                        None => {
                            if conn
                                .chat
                                .selection
                                .as_ref()
                                .is_some_and(|s| s.block == block)
                            {
                                conn.chat.selection = None;
                            }
                        }
                    }
                }
            }
            Message::OpenMessageMenu(message_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.message_menu = Some(message_id);
                }
            }
            Message::CloseMessageMenu => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.message_menu = None;
                }
            }
            Message::ToggleReactionPicker(message_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.message_menu = None;
                    if conn.chat.reaction_picker_for.as_deref() == Some(message_id.as_str()) {
                        conn.chat.reaction_picker_for = None;
                    } else {
                        conn.chat.reaction_picker_for = Some(message_id);
                    }
                }
            }
            Message::ToggleReaction { message_id, emoji } => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.chat.reaction_picker_for.as_deref() == Some(message_id.as_str())
                {
                    conn.chat.reaction_picker_for = None;
                }
                self.send_cmd(ClientCommand::ToggleReaction { message_id, emoji });
            }
            Message::MarkdownParsed(parsed) => return self.handle_markdown_parsed(*parsed),
            // Mentions are drawn as pills, not links.
            Message::MarkdownLinkClicked(uri) if uri.starts_with(mentions::LINK_SCHEME) => {}
            Message::MarkdownLinkClicked(uri) => {
                if let Some(url) = crate::links::parse_browser_url(&uri) {
                    tracing::debug!(%url, "opening chat link in browser");
                    let target = url.clone();
                    return Task::perform(
                        tokio::task::spawn_blocking(move || crate::links::open_url(&target)),
                        move |res| {
                            let error = match res {
                                Ok(Ok(())) => None,
                                Ok(Err(err)) => Some(err),
                                Err(err) => Some(err.to_string()),
                            };
                            Message::LinkOpenResult { url, error }
                        },
                    );
                }
                tracing::debug!(%uri, "copying non-http chat link instead of opening");
                self.show_toast(format!("Copied link: {uri}"));
                return clipboard::write(uri);
            }
            Message::LinkOpenResult { url, error } => {
                if let Some(err) = error {
                    tracing::warn!(%url, error = %err, "failed to open chat link in browser");
                    self.show_toast("Could not open link; copied to clipboard");
                    return clipboard::write(url);
                }
            }
            Message::JoinVoiceChannel(channel_id) => self.handle_join_voice_channel(channel_id),
            Message::LeaveVoicePressed => self.send_cmd(ClientCommand::LeaveVoice),
            Message::OpenShareDialog { new_source } => self.handle_open_share_dialog(new_source),
            Message::ShareDialog(msg) => self.handle_share_dialog(msg),
            Message::StopScreenShare => self.send_cmd(ClientCommand::StopScreenShare),
            Message::StartWebcam => self.handle_start_webcam(),
            Message::StopWebcam => self.send_cmd(ClientCommand::StopWebcam),
            Message::WatchStream(track_id) => {
                self.send_cmd(ClientCommand::WatchVideoStream {
                    track_id,
                    include_audio: true,
                });
            }
            Message::StopWatchingStream(track_id) => {
                self.send_cmd(ClientCommand::StopWatchingVideoStream { track_id });
            }
            Message::SetOwnStreamHidden { track_id, hidden } => {
                if let Some(conn) = self.voice_server_mut()
                    && conn.set_local_video_hidden(track_id, hidden)
                {
                    tracing::debug!(track_id, hidden, "own stream preview visibility changed");
                }
            }
            Message::SetVideoLayout(layout) => {
                let tracks = self.active_video_tracks();
                self.video_stage.set_layout(layout, &tracks);
                tracing::debug!(?layout, "video stage layout changed");
            }
            Message::SpotlightStream(track_id) => {
                let tracks = self.active_video_tracks();
                if self.video_stage.spotlight(track_id, &tracks) {
                    tracing::debug!(track_id, "video tile spotlighted");
                }
            }
            Message::ToggleFilmstrip => self.video_stage.toggle_filmstrip(),
            Message::TogglePinStreamStats(track_id) => {
                if self.show_stream_info {
                    self.video_stage.toggle_pinned_stats(track_id);
                }
            }
            Message::UnpinStreamStats => self.video_stage.unpin_stats(),
            Message::OpenPopoutWindow => {
                self.video_stage.unpin_stats();
                return self.open_popout_window();
            }
            Message::PopOutStream(track_id) => {
                self.video_stage.unpin_stats();
                let tracks = self.active_video_tracks();
                if tracks.len() > 1 {
                    self.video_stage.spotlight(track_id, &tracks);
                }
                return self.open_popout_window();
            }
            Message::ClosePopoutWindow => {
                self.video_stage.unpin_stats();
                return self.close_popout_window();
            }
            Message::FocusPopoutWindow => {
                if let Some(id) = self.popout_window {
                    return window::gain_focus(id);
                }
            }
            Message::TogglePopoutOnTop => return self.handle_toggle_popout_on_top(),
            Message::ToggleStreamFullscreen(track_id) => {
                return self.handle_toggle_stream_fullscreen(track_id);
            }
            Message::ExitStreamFullscreen => return self.exit_stream_fullscreen(),
            Message::ToggleSelfMute => self.handle_toggle_self_mute(),
            Message::ToggleSelfDeafen => self.handle_toggle_self_deafen(),
            Message::SetBitrateKbps(kbps) => {
                self.bitrate_kbps = kbps;
                self.send_cmd(ClientCommand::SetBitrateKbps(kbps));
            }
            Message::SetInputMode(mode) => {
                self.input_mode = mode;
                self.ptt_pressed = false;
                self.send_cmd(ClientCommand::SetSavedInputMode(mode));
            }
            Message::SetVadThresholdDbfs(threshold) => {
                self.vad_threshold_dbfs = threshold;
                self.send_cmd(ClientCommand::SetVadThresholdDbfs(threshold));
            }
            Message::SetPttKey(key) => {
                self.ptt_key = key;
                self.send_cmd(ClientCommand::SetPttKey(key));
            }
            Message::SetNoiseSuppression(mode) => {
                self.dsp_config.noise_suppression = mode;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::ToggleAec => {
                self.dsp_config.echo_cancellation = !self.dsp_config.echo_cancellation;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::ToggleAgc => {
                self.dsp_config.auto_gain_control = !self.dsp_config.auto_gain_control;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::ToggleHpf => {
                self.dsp_config.high_pass_filter = !self.dsp_config.high_pass_filter;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::SelectCaptureDevice(opt) => {
                self.capture_device_id = opt.id.clone();
                self.send_cmd(ClientCommand::SetCaptureDevice(opt.id));
            }
            Message::SelectPlaybackDevice(opt) => {
                self.playback_device_id = opt.id.clone();
                self.send_cmd(ClientCommand::SetPlaybackDevice(opt.id));
            }
            Message::SelectWebcamDevice(opt) => {
                self.webcam_device_id = opt.id.clone();
                self.send_cmd(ClientCommand::SetWebcamDevice(opt.id));
            }
            Message::ToggleSoundsEnabled => self.handle_toggle_sounds_enabled(),
            Message::SoundVolumeDragged(volume) => {
                self.sound_volume = volume.clamp(0.0, 1.0);
            }
            Message::SoundVolumeReleased => self.handle_sound_volume_released(),
            Message::PreviewSound(effect) => {
                self.send_cmd(ClientCommand::PreviewSound(effect));
            }
            Message::ShowSoundboard(open) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                    conn.soundboard_open = open;
                }
            }
            Message::SoundboardNameChanged(name) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.soundboard_name_input = name;
                }
            }
            Message::SoundboardFilterChanged(filter) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.soundboard_filter_input = filter;
                }
            }
            Message::PickSoundboardFile => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose soundboard audio clip (max 10s)")
                        .add_filter("Audio clips", SUPPORTED_CLIP_EXTENSIONS)
                        .pick_file(),
                    |file| Message::SoundboardFilePicked(file.map(|f| f.path().to_path_buf())),
                );
            }
            Message::SoundboardFilePicked(path) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(path) = path
                {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        conn.soundboard_name_input = stem
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(entmoot_proto::MAX_SOUNDBOARD_NAME_CHARS)
                            .collect();
                    }
                    conn.soundboard_pending_file = Some(path);
                }
            }
            Message::SubmitSoundboardSound => {
                let pending = self.connected.as_mut().and_then(|conn| {
                    if conn.soundboard_uploading {
                        return None;
                    }
                    let name = conn.soundboard_name_input.trim().to_string();
                    if !is_valid_soundboard_name(&name) {
                        return None;
                    }
                    let path = conn.soundboard_pending_file.clone()?;
                    conn.soundboard_uploading = true;
                    let emoji = conn.soundboard_emoji_input.trim().to_string();
                    Some((name, emoji, path))
                });
                if let Some((name, emoji, path)) = pending {
                    self.send_cmd(ClientCommand::CreateSoundboardSound { name, emoji, path });
                }
            }
            Message::DeleteSoundboardSound(sound_id) => {
                let allowed = self.connected.as_ref().is_some_and(|conn| {
                    conn.soundboard_sounds
                        .iter()
                        .find(|s| s.id == sound_id)
                        .is_some_and(|s| conn.can_manage_soundboard_sound(s))
                });
                if allowed {
                    self.send_cmd(ClientCommand::DeleteSoundboardSound { sound_id });
                }
            }
            Message::StartRenameSoundboardSound(sound_id) => {
                if self.start_clip_rename(sound_id) {
                    return operation::focus(CLIP_RENAME_INPUT_ID);
                }
            }
            Message::RenameSoundboardDraftChanged(draft) => {
                if let Some(rename) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.server_settings.as_mut())
                    .and_then(|settings| settings.clip_rename.as_mut())
                {
                    rename.draft = draft;
                }
            }
            Message::SubmitRenameSoundboardSound => self.submit_clip_rename(),
            Message::CancelRenameSoundboardSound => {
                if let Some(settings) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.server_settings.as_mut())
                {
                    settings.clip_rename = None;
                }
            }
            Message::ToggleEmojiPicker(target) => {
                if self.toggle_emoji_picker(target) {
                    return operation::focus(EMOJI_SEARCH_ID);
                }
            }
            Message::EmojiTabPicked(tab) => {
                if let Some(picker) = self.emoji_picker_mut() {
                    picker.tab = tab;
                    picker.search.clear();
                    picker.rewind();
                    // The click took the focus from the search field, which Enter needs.
                    return Task::batch([
                        operation::snap_to(EMOJI_GRID_ID, RelativeOffset::START),
                        operation::focus(EMOJI_SEARCH_ID),
                    ]);
                }
            }
            Message::EmojiSearchChanged(search) => {
                if let Some(picker) = self.emoji_picker_mut() {
                    picker.search = search;
                    picker.rewind();
                    return operation::snap_to(EMOJI_GRID_ID, RelativeOffset::START);
                }
            }
            Message::PickEmoji(emoji) => return self.pick_emoji(&emoji),
            Message::SubmitEmojiSearch => {
                let highlighted = self
                    .emoji_picker_mut()
                    .and_then(|picker| picker.highlighted_emoji());
                if let Some(emoji) = highlighted {
                    return self.pick_emoji(emoji);
                }
            }
            Message::EmojiHighlighted(index) => {
                if let Some(picker) = self.emoji_picker_mut() {
                    picker.highlighted = index;
                }
            }
            Message::EmojiGridScrolled(scroll_y) => {
                if let Some(picker) = self.emoji_picker_mut() {
                    picker.scroll_y = scroll_y;
                }
            }
            Message::CloseEmojiPicker => return self.close_emoji_picker(),
            Message::PlaySoundboardSound(sound_id) => {
                self.send_cmd(ClientCommand::PlaySoundboardSound { sound_id });
            }
            Message::PreviewSoundboardSound(sound_id) => {
                self.send_cmd(ClientCommand::PreviewSoundboardSound { sound_id });
            }
            Message::ToggleSoundboardMuted => {
                self.soundboard_muted = !self.soundboard_muted;
                self.send_cmd(ClientCommand::SetSoundboardMuted(self.soundboard_muted));
            }
            Message::SoundboardVolumeDragged(volume) => {
                self.soundboard_volume = volume.clamp(0.0, 1.0);
            }
            Message::SoundboardVolumeReleased => {
                self.send_cmd(ClientCommand::SetSoundboardVolume(self.soundboard_volume));
            }
            Message::SetStreamQuality(kind, quality) => {
                *self.stream_quality_mut(kind) = quality;
                self.send_cmd(ClientCommand::SetStreamQuality { kind, quality });
            }
            Message::StreamBitrateDragged(kind, kbps) => {
                self.stream_quality_mut(kind).bitrate_kbps = kbps;
            }
            Message::StreamBitrateReleased(kind) => {
                let quality = self.stream_quality(kind);
                self.send_cmd(ClientCommand::SetStreamQuality { kind, quality });
            }
            Message::ToggleStreamInfo => {
                self.show_stream_info = !self.show_stream_info;
                self.send_cmd(ClientCommand::SetShowStreamInfo(self.show_stream_info));
            }
            Message::ToggleAudioInfo => {
                self.show_audio_info = !self.show_audio_info;
                self.send_cmd(ClientCommand::SetShowAudioInfo(self.show_audio_info));
            }
            Message::CheckForUpdates => self.send_cmd(ClientCommand::CheckForUpdates),
            Message::ToggleCheckForUpdates => {
                self.check_for_updates = !self.check_for_updates;
                self.send_cmd(ClientCommand::SetCheckForUpdates(self.check_for_updates));
            }
            Message::InstallUpdate => {
                self.update_banner_dismissed = false;
                self.send_cmd(ClientCommand::InstallUpdate);
            }
            Message::RestartToUpdate => {
                tracing::info!("closing to restart into the updated app");
                RESTART_AFTER_EXIT.store(true, Ordering::Relaxed);
                let close_main = window::close(self.main_window);
                return Task::batch([close_main, self.begin_shutdown()]);
            }
            Message::DismissUpdateBanner => self.update_banner_dismissed = true,
            Message::CopyReleaseLink(url) => {
                self.show_toast("Release link copied to clipboard");
                return clipboard::write(url);
            }
            Message::RefreshDevicesPressed => {
                self.send_cmd(ClientCommand::RefreshDevices);
                self.send_cmd(ClientCommand::RefreshVideoSources);
            }
            Message::ToggleMicTest => self.handle_toggle_mic_test(),
            Message::TrackVolumeChanged { track_id, volume } => {
                self.dragging_volume_track = Some(track_id);
                self.track_volumes.insert(track_id, volume);
                self.send_cmd(ClientCommand::SetTrackVolume { track_id, volume });
            }
            Message::TrackVolumeReleased(track_id) => {
                if self.dragging_volume_track == Some(track_id) {
                    self.dragging_volume_track = None;
                }
            }
            Message::ParticipantCardEntered(track_id) => {
                self.hovered_participant = Some(track_id);
            }
            Message::ParticipantCardExited(track_id) => {
                if self.hovered_participant == Some(track_id) {
                    self.hovered_participant = None;
                }
            }
            Message::ToggleTrackMute(track_id) => {
                let muted = !self.track_mutes.get(&track_id).copied().unwrap_or(false);
                self.track_mutes.insert(track_id, muted);
                self.send_cmd(ClientCommand::SetTrackMuted { track_id, muted });
            }
            Message::OpenCreateChannel(kind) => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_channels()
                {
                    conn.channel_dialog = Some(ChannelDialog::create(kind));
                    return operation::focus(CHANNEL_NAME_INPUT_ID);
                }
            }
            Message::OpenChannelSettings(channel_id) => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_channels()
                    && let Some(channel) = conn.channels.iter().find(|c| c.id == channel_id)
                {
                    conn.channel_dialog = Some(ChannelDialog::edit(channel));
                    return operation::focus(CHANNEL_NAME_INPUT_ID);
                }
            }
            Message::ChannelDialog(msg) => self.handle_channel_dialog(msg),
            Message::ChannelDragStarted(channel_id) => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_channels()
                    && conn.voice_user_drag.is_none()
                {
                    conn.channel_drag = Some(ChannelDrag::new(channel_id));
                }
            }
            Message::ChannelDragOver(channel_id, edge) => {
                if let Some(drag) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.channel_drag.as_mut())
                {
                    drag.over = Some((channel_id, edge));
                }
            }
            Message::ChannelDropped => self.handle_channel_dropped(),
            Message::VoiceUserDragStarted {
                user_id,
                from_channel_id,
            } => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_move_voice_user(&user_id)
                {
                    conn.channel_drag = None;
                    conn.voice_user_drag = Some(VoiceUserDrag {
                        user_id,
                        from_channel_id,
                        over_channel_id: None,
                    });
                }
            }
            Message::VoiceUserDragOver(channel_id) => {
                if let Some(drag) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.voice_user_drag.as_mut())
                {
                    drag.over_channel_id =
                        (channel_id != drag.from_channel_id).then_some(channel_id);
                }
            }
            Message::VoiceUserDragLeave(channel_id) => {
                if let Some(drag) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.voice_user_drag.as_mut())
                    && drag.over_channel_id.as_deref() == Some(channel_id.as_str())
                {
                    drag.over_channel_id = None;
                }
            }
            Message::VoiceUserDropped => self.handle_voice_user_dropped(),
            Message::CreateInvitePressed => {
                let mut expires_in_secs = DEFAULT_INVITE_EXPIRY_SECS;
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                    // The server refuses longer invites from Members.
                    if let Some(settings) = &conn.server_settings
                        && settings.page == ServerSettingsPage::InvitesAndBans
                        && conn.can_manage_channels()
                    {
                        expires_in_secs = settings.invite_expiry_secs;
                    }
                }
                self.send_cmd(ClientCommand::CreateInvite {
                    role: Role::Member,
                    max_uses: 5,
                    expires_in_secs,
                });
            }
            Message::CopyInvitePressed(uri) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.latest_invite = None;
                }
                self.show_toast("Invite URI copied to clipboard");
                return clipboard::write(uri);
            }
            Message::DismissInvite => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.latest_invite = None;
                }
            }
            Message::DismissError => {
                self.error_banner = None;
            }
        }
        Task::none()
    }

    fn handle_keyboard_event(&mut self, ev: keyboard::Event) -> Task<Message> {
        let is_escape = matches!(
            &ev,
            keyboard::Event::KeyPressed {
                key: Key::Named(keyboard::key::Named::Escape),
                ..
            }
        );
        if is_escape && self.fullscreen.is_some() {
            return self.exit_stream_fullscreen();
        }
        if is_escape
            && (self.confirm_remove_saved.take().is_some()
                || self.connected.as_mut().is_some_and(|conn| {
                    let closed_share = conn.share_dialog.take().is_some();
                    if closed_share {
                        self.capture_thumbnails.clear();
                    }
                    conn.chat.message_menu.take().is_some()
                        || conn.participant_menu.take().is_some()
                        || conn.confirm_removal.take().is_some()
                        || conn.confirm_owner.take().is_some()
                        || conn.profile.take().is_some()
                        || conn.channel_dialog.take().is_some()
                        || conn.channel_drag.take().is_some()
                        || conn.voice_user_drag.take().is_some()
                        || closed_share
                        || std::mem::take(&mut conn.soundboard_open)
                        || std::mem::take(&mut conn.confirm_leave)
                        || std::mem::take(&mut conn.server_menu_open)
                        || conn.emoji_picker.take().is_some()
                        || conn
                            .server_settings
                            .as_mut()
                            .is_some_and(|settings| settings.clip_rename.take().is_some())
                        || conn.chat.selection.take().is_some()
                }))
        {
            return Task::none();
        }
        if is_escape && self.close_image_viewer() {
            return Task::none();
        }
        if is_escape && self.settings_page.is_some() {
            self.close_settings();
            return Task::none();
        }
        if is_escape
            && self
                .connected
                .as_ref()
                .is_some_and(|conn| conn.server_settings.is_some())
        {
            self.close_server_settings();
            return Task::none();
        }
        if is_escape
            && self.visible_text_channel_id().is_some()
            && self
                .connected
                .as_mut()
                .is_some_and(ConnectedServerState::close_search)
        {
            return Task::none();
        }
        if self.input_mode == SavedInputMode::PushToTalk {
            self.handle_keyboard_ptt(ev);
        }
        Task::none()
    }

    /// Closes the image viewer. Returns false if it was not open.
    fn close_image_viewer(&mut self) -> bool {
        let closed = self
            .connected
            .as_mut()
            .is_some_and(|conn| conn.image_viewer.take().is_some());
        if closed {
            self.sync_images();
        }
        closed
    }

    /// Hides the main window in the tray while there is one, and closes any other window
    /// (which, for the main window, quits).
    fn handle_window_close_requested(&mut self, id: window::Id) -> Task<Message> {
        if id != self.main_window || !self.tray_ready || self.shutting_down {
            return window::close(id);
        }
        tracing::info!("main window hidden in the tray");
        // Hiding leaves fullscreen too.
        if self.fullscreen.is_some_and(|fs| fs.window == id) {
            self.fullscreen = None;
        }
        window::set_mode(id, window::Mode::Hidden)
    }

    fn handle_tray_event(&mut self, event: TrayEvent) -> Task<Message> {
        match event {
            TrayEvent::Ready => {
                self.tray_ready = true;
                Task::none()
            }
            TrayEvent::Show => {
                let id = self.main_window;
                Task::batch([
                    window::set_mode(id, window::Mode::Windowed),
                    window::minimize(id, false),
                    window::gain_focus(id),
                ])
            }
            TrayEvent::Quit => {
                tracing::info!("quitting from the tray");
                Task::batch([window::close(self.main_window), self.begin_shutdown()])
            }
        }
    }

    fn handle_window_closed(&mut self, id: window::Id) -> Task<Message> {
        self.focused_windows.remove(&id);
        if id == self.main_window {
            tracing::info!("main window closed; shutting down");
            return self.begin_shutdown();
        }
        if self.popout_window == Some(id) {
            self.popout_window = None;
            self.popout_on_top = false;
            if self.fullscreen.is_some_and(|fs| fs.window == id) {
                self.fullscreen = None;
            }
            tracing::info!("video popout window closed by user");
        }
        Task::none()
    }

    fn handle_channel_dialog(&mut self, msg: ChannelDialogMsg) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let Some(dialog) = conn.channel_dialog.as_mut() else {
            return;
        };
        let cmd = match dialog.update(msg) {
            DialogOutcome::Keep => None,
            DialogOutcome::Send(cmd) => Some(cmd),
            DialogOutcome::Close(cmd) => {
                conn.channel_dialog = None;
                cmd
            }
        };
        if let Some(cmd) = cmd {
            self.send_cmd(cmd);
        }
    }

    fn handle_channel_dropped(&mut self) {
        if let Some(conn) = self.connected.as_mut()
            && let Some(drag) = conn.channel_drag.take()
            && let Some(kind) = conn
                .channels
                .iter()
                .find(|c| c.id == drag.channel_id)
                .map(|c| c.kind)
            && let Some(position) = drag.new_position(
                conn.channels
                    .iter()
                    .filter(|c| c.kind == kind)
                    .map(|c| c.id.as_str()),
            )
        {
            self.send_cmd(ClientCommand::UpdateChannel {
                channel_id: drag.channel_id,
                changes: ChannelChanges {
                    position: Some(position),
                    ..ChannelChanges::default()
                },
            });
        }
    }

    fn handle_voice_user_dropped(&mut self) {
        let action = self.connected.as_mut().and_then(|conn| {
            let drag = conn.voice_user_drag.take()?;
            let target_channel_id = drag.over_channel_id?;
            if target_channel_id == drag.from_channel_id {
                return None;
            }
            let is_voice = conn
                .channels
                .iter()
                .any(|c| c.id == target_channel_id && c.kind == ChannelKind::ChannelVoice as i32);
            if !is_voice {
                return None;
            }
            if drag.user_id == conn.self_user.id {
                Some(ClientCommand::JoinVoice {
                    channel_id: target_channel_id,
                })
            } else if conn.can_move_voice_user(&drag.user_id) {
                Some(ClientCommand::MoveVoiceUser {
                    user_id: drag.user_id,
                    target_channel_id,
                })
            } else {
                None
            }
        });
        if let Some(cmd) = action {
            self.send_cmd(cmd);
        }
    }
}
