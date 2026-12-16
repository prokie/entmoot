//! Text chat, composer, mention completion, attachment upload/save, and Markdown update handlers.

use std::path::PathBuf;

use entmoot_client_core::{ClientCommand, MessagePage, UploadId};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::AttachmentInfo;
use iced::widget::operation;
use iced::widget::scrollable::AbsoluteOffset;
use iced::{Task, window};

use super::search::scroll_to_jump_target;
use crate::attachments::{self, SaveState};
use crate::chat::{ChatApplyOutcome, EditTarget, MESSAGE_PAGE_LIMIT, ParsedMarkdown, ReplyTarget};
use crate::mentions;
use crate::message::{ActiveStage, Arrow, MentionKey, Message};
use crate::state::{ComposerPaste, ConnectedServerState, EntmootApp, MentionPicker};
use crate::subscription::parse_markdown;
use crate::{CHAT_TIMELINE_ID, COMPOSER_INPUT_ID, EMOJI_GRID_ID, emoji};

impl EntmootApp {
    pub(super) fn select_text_channel(&mut self, id: String) -> Task<Message> {
        self.show_text_channel(id, None)
    }

    /// Shows the text channel `id` at its newest message, or at `message_id`, lit up.
    pub(super) fn show_text_channel(
        &mut self,
        id: String,
        message_id: Option<&str>,
    ) -> Task<Message> {
        self.show_connected_server();
        self.close_all_settings();
        let Some(conn) = self.connected.as_mut() else {
            return Task::none();
        };
        conn.selected_text_channel = Some(id.clone());
        conn.active_stage = ActiveStage::TextChat;
        conn.mention_picker = MentionPicker::default();
        if conn
            .chat
            .replying_to
            .as_ref()
            .is_some_and(|r| r.channel_id != id)
        {
            conn.chat.replying_to = None;
        }
        conn.chat.reaction_picker_for = None;
        conn.chat.message_menu = None;
        conn.chat.selection = None;
        conn.chat.jumped_to = None;
        let page = match message_id {
            Some(message_id) => conn.chat.begin_jump(&id, message_id),
            None => conn
                .chat
                .begin_initial_load(&id)
                .then_some(MessagePage::Newest),
        };
        if let Some(page) = page {
            self.load_messages(id, page);
            self.sync_images();
            return Task::none();
        }
        if let Some((channel_id, last_read_message_id)) = conn.chat.mark_channel_visible(&id) {
            self.send_cmd(ClientCommand::MarkRead {
                channel_id,
                last_read_message_id,
            });
        }
        self.sync_images();
        if message_id.is_some() {
            scroll_to_jump_target()
        } else {
            operation::snap_to_end(CHAT_TIMELINE_ID)
        }
    }

    /// Asks for the `page` of `channel_id` that the chat has marked as loading.
    pub(super) fn load_messages(&self, channel_id: String, page: MessagePage) {
        self.send_cmd(ClientCommand::LoadMessages {
            channel_id,
            page,
            limit: MESSAGE_PAGE_LIMIT,
        });
    }

    pub(super) fn handle_chat_draft_changed(&mut self, value: String) {
        if let Some(conn) = self.connected.as_mut()
            && let Some(ch_id) = conn.selected_text_channel.clone()
        {
            conn.chat.set_draft(&ch_id, value);
            conn.chat.selection = None;
            conn.mention_picker = MentionPicker::default();
        }
    }

    pub(super) fn handle_chat_draft_pasted(&mut self, value: String) {
        if let Some(conn) = self.connected.as_mut()
            && let Some(channel_id) = conn.selected_text_channel.clone()
        {
            conn.mention_picker = MentionPicker::default();
            conn.composer_paste = Some(ComposerPaste {
                channel_id: channel_id.clone(),
                before: conn.chat.draft(&channel_id).to_string(),
                after: value.clone(),
            });
            conn.chat.set_draft(&channel_id, value);
            self.send_cmd(ClientCommand::AttachClipboard { channel_id });
        }
    }

    pub(super) fn handle_send_chat(&mut self) -> Task<Message> {
        // Enter picks the highlighted mention suggestion while they show.
        if self
            .connected
            .as_mut()
            .is_some_and(ConnectedServerState::accept_mention)
        {
            return operation::focus(COMPOSER_INPUT_ID);
        }
        if let Some(channel_id) = self
            .connected
            .as_ref()
            .and_then(|conn| conn.selected_text_channel.clone())
        {
            self.send_chat(channel_id);
        }
        Task::none()
    }

    pub(super) fn handle_mention_key(&mut self, key: MentionKey) -> Task<Message> {
        let Some(conn) = self.connected.as_mut() else {
            return Task::none();
        };
        let Some(count) = conn.mention_suggestions().map(|(_, found)| found.len()) else {
            return Task::none();
        };
        let selected = conn.mention_picker.selected.min(count - 1);
        match key {
            MentionKey::Previous => {
                conn.mention_picker.selected = (selected + count - 1) % count;
            }
            MentionKey::Next => conn.mention_picker.selected = (selected + 1) % count,
            MentionKey::Accept => {
                if conn.accept_mention() {
                    return operation::focus(COMPOSER_INPUT_ID);
                }
            }
        }
        Task::none()
    }

    /// Moves the open emoji picker's highlight, scrolling its grid to show it, or else (up and
    /// down) through the mention suggestions.
    pub(super) fn handle_arrow_key(&mut self, arrow: Arrow) -> Task<Message> {
        let Some(picker) = self.emoji_picker_mut() else {
            return match arrow {
                Arrow::Up => self.handle_mention_key(MentionKey::Previous),
                Arrow::Down => self.handle_mention_key(MentionKey::Next),
                Arrow::Left | Arrow::Right => Task::none(),
            };
        };
        picker.highlighted = emoji::step(picker.highlighted, picker.shown().len(), arrow);
        match emoji::scroll_to_show(picker.highlighted, picker.scroll_y) {
            Some(y) => {
                picker.scroll_y = y;
                operation::scroll_to(
                    EMOJI_GRID_ID,
                    AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    },
                )
            }
            None => Task::none(),
        }
    }

    pub(super) fn handle_paste_shortcut(&mut self) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        // This paste put no text in the composer, so nothing is undone if it holds files.
        conn.composer_paste = None;
        if conn.chat.editing.is_none()
            && let Some(channel_id) = self.visible_text_channel_id()
        {
            self.send_cmd(ClientCommand::AttachClipboard { channel_id });
        }
    }

    pub(super) fn handle_remove_upload(&mut self, upload_id: UploadId) {
        let removed = self
            .connected
            .as_mut()
            .and_then(|c| c.uploads.remove(upload_id));
        if removed.is_some_and(|u| matches!(u.state, attachments::UploadState::Uploading { .. })) {
            self.send_cmd(ClientCommand::CancelUpload { upload_id });
            self.send_after_uploads();
        }
    }

    pub(super) fn handle_save_target_chosen(&mut self, attachment: AttachmentInfo, dest: PathBuf) {
        let Ok(hash) = BlobHash::parse(&attachment.blob_hash) else {
            tracing::debug!(hash = %attachment.blob_hash, "attachment has a malformed hash");
            return;
        };
        if let Some(conn) = self.connected.as_mut() {
            conn.saves.insert(
                attachment.id.clone(),
                SaveState::Saving { received_bytes: 0 },
            );
        }
        self.send_cmd(ClientCommand::SaveAttachment {
            attachment_id: attachment.id,
            hash,
            dest,
        });
    }

    /// Loads the selected channel's messages just before, or after, those shown.
    pub(super) fn handle_load_adjacent_messages(&mut self, newer: bool) {
        let request = self.connected.as_mut().and_then(|conn| {
            let channel_id = conn.selected_text_channel.clone()?;
            let page = if newer {
                conn.chat.begin_load_newer(&channel_id)?
            } else {
                conn.chat.begin_load_older(&channel_id)?
            };
            Some((channel_id, page))
        });
        if let Some((channel_id, page)) = request {
            self.load_messages(channel_id, page);
        }
    }

    pub(super) fn handle_start_reply(
        &mut self,
        channel_id: String,
        message_id: String,
        author_name: String,
        snippet: String,
    ) {
        if let Some(conn) = self.connected.as_mut() {
            conn.chat.message_menu = None;
            conn.chat.replying_to = Some(ReplyTarget {
                channel_id,
                message_id,
                author_name,
                snippet,
            });
        }
    }

    pub(super) fn handle_start_edit(&mut self, message_id: String, content: String) {
        if let Some(conn) = self.connected.as_mut() {
            conn.chat.message_menu = None;
            conn.chat.selection = None;
            let (draft, mention_picks) = mentions::to_editable(&content, &conn.users);
            conn.chat.editing = Some(EditTarget {
                message_id,
                draft,
                mention_picks,
            });
        }
    }

    pub(super) fn handle_submit_edit(&mut self) {
        let pending = self.connected.as_mut().and_then(|conn| {
            let edit = conn.chat.editing.as_ref()?;
            let trimmed = edit.draft.trim();
            if trimmed.is_empty() {
                return None;
            }
            let content = mentions::encode(trimmed, &conn.users, &edit.mention_picks);
            let message_id = edit.message_id.clone();
            conn.chat.editing = None;
            Some((message_id, content))
        });
        if let Some((message_id, content)) = pending {
            self.send_cmd(ClientCommand::EditMessage {
                message_id,
                content,
            });
        }
    }

    pub(super) fn handle_markdown_parsed(&mut self, parsed: ParsedMarkdown) -> Task<Message> {
        let visible = self.visible_text_channel_id();
        let channel_id = parsed.job.channel_id.clone();
        let newest = self
            .connected
            .as_mut()
            .is_some_and(|conn| conn.chat.apply_parsed_markdown(parsed));
        // The newest message's height changed after its arrival snapped to it.
        if newest && visible.as_deref() == Some(channel_id.as_str()) {
            return operation::snap_to_end(CHAT_TIMELINE_ID);
        }
        Task::none()
    }

    /// Carries out what a [`crate::chat::ChatStore`] change asks for: persisting the read marker,
    /// scrolling the timeline to the bottom or the message we jumped to, and parsing Markdown off
    /// the UI thread.
    pub(super) fn apply_chat_outcome(&mut self, outcome: ChatApplyOutcome) -> Task<Message> {
        self.sync_images();
        // Someone mentioned us while no window of ours has focus: flash the taskbar entry.
        let attention = if outcome.mentioned && self.focused_windows.is_empty() {
            window::request_user_attention(
                self.main_window,
                Some(window::UserAttention::Informational),
            )
        } else {
            Task::none()
        };
        if let Some((channel_id, last_read_message_id)) = outcome.mark_read {
            self.send_cmd(ClientCommand::MarkRead {
                channel_id,
                last_read_message_id,
            });
        }
        let has_jobs = !outcome.markdown_jobs.is_empty();
        let parsed = Task::batch(outcome.markdown_jobs.into_iter().map(parse_markdown));
        let (scroll, parsed) = if outcome.show_jump_target {
            let parsed = if has_jobs {
                parsed.chain(Task::done(Message::ScrollToJumpTarget))
            } else {
                parsed
            };
            (scroll_to_jump_target(), parsed)
        } else if outcome.snap_to_bottom {
            (operation::snap_to_end(CHAT_TIMELINE_ID), parsed)
        } else {
            (Task::none(), parsed)
        };
        Task::batch([parsed, scroll, attention])
    }

    /// Sends the composer's message in `ch_id`: its draft (with mentions as tokens), the reply
    /// it answers and its uploaded files. If files are still uploading, it is sent once they
    /// have finished instead. An older part of the channel makes way for its newest messages,
    /// which ours joins.
    pub(super) fn send_chat(&mut self, ch_id: String) {
        let pending = self.connected.as_mut().and_then(|conn| {
            // The core drops requests while it reconnects; the draft waits.
            if conn.reconnect_attempt.is_some() {
                return None;
            }
            if conn.uploads.any_in_progress(&ch_id) {
                conn.send_after_uploads = Some(ch_id);
                return None;
            }
            let attachments = conn.uploads.ready_attachments(&ch_id);
            let content = conn.chat.draft(&ch_id).trim().to_string();
            if content.is_empty() && attachments.is_empty() {
                return None;
            }
            let picks = conn.chat.take_mention_picks(&ch_id);
            let content = mentions::encode(&content, &conn.users, &picks);
            conn.chat.set_draft(&ch_id, String::new());
            conn.mention_picker = MentionPicker::default();
            conn.uploads.clear(&ch_id);
            let reply_to_id = conn
                .chat
                .replying_to
                .take()
                .filter(|r| r.channel_id == ch_id)
                .map(|r| r.message_id);
            conn.chat.jumped_to = None;
            let to_present =
                conn.chat.shows_older_part(&ch_id) && conn.chat.begin_initial_load(&ch_id);
            Some((ch_id, content, reply_to_id, attachments, to_present))
        });
        if let Some((channel_id, content, reply_to_id, attachments, to_present)) = pending {
            if to_present {
                self.load_messages(channel_id.clone(), MessagePage::Newest);
            }
            self.send_cmd(ClientCommand::SendMessage {
                channel_id,
                content,
                reply_to_id,
                attachments,
            });
        }
    }

    /// Sends the message whose Send was pressed while its files uploaded, once none is still
    /// uploading. A failed upload cancels it, so the failure stays in the composer to be seen.
    pub(super) fn send_after_uploads(&mut self) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let Some(ch_id) = conn.send_after_uploads.clone() else {
            return;
        };
        if conn.uploads.any_in_progress(&ch_id) {
            return;
        }
        conn.send_after_uploads = None;
        let failed = conn
            .uploads
            .for_channel(&ch_id)
            .iter()
            .any(|u| matches!(u.state, attachments::UploadState::Failed(_)));
        if !failed {
            self.send_chat(ch_id);
        }
    }

    /// Uploads `paths` for the visible text channel's next message.
    pub(super) fn attach_files(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        match self.visible_text_channel_id() {
            Some(channel_id) => self.send_cmd(ClientCommand::AttachFiles { channel_id, paths }),
            None => {
                self.error_banner = Some("Open a text channel to attach files".to_string());
            }
        }
    }
}
