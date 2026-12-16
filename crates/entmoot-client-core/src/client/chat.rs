//! Text chat, search, reactions, and read-state RPCs on [`ClientSession`].

use entmoot_proto::wire::{
    ChatMessage, DeleteMessageRequest, EditMessageRequest, ListMessagesRequest,
    ListMessagesResponse, MarkReadRequest, NewAttachment, ReactionSummary, SearchMessagesRequest,
    SearchMessagesResponse, SendMessageRequest, ToggleReactionRequest, client_envelope,
    server_envelope,
};

use super::{ClientError, ClientSession};

/// The part of a text channel's history [`ClientSession::list_messages`] fetches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessagePage {
    /// The newest messages.
    Newest,
    /// The newest messages older than the one with this ID.
    Before(String),
    /// The oldest messages newer than the one with this ID.
    After(String),
    /// The message with this ID and those on either side of it.
    Around(String),
}

impl ClientSession {
    /// Sends a new text message (optionally replying to an existing message) in a text channel.
    pub async fn send_message(
        &mut self,
        channel_id: impl Into<String>,
        content: impl Into<String>,
        reply_to_id: Option<String>,
    ) -> Result<ChatMessage, ClientError> {
        self.send_message_with_attachments(channel_id, content, reply_to_id, Vec::new())
            .await
    }

    /// Sends a new message with files uploaded beforehand through [`Self::blob_transport`].
    /// `content` may be empty when there are attachments.
    pub async fn send_message_with_attachments(
        &mut self,
        channel_id: impl Into<String>,
        content: impl Into<String>,
        reply_to_id: Option<String>,
        attachments: Vec<NewAttachment>,
    ) -> Result<ChatMessage, ClientError> {
        match self
            .request(client_envelope::Payload::SendMessage(SendMessageRequest {
                channel_id: channel_id.into(),
                content: content.into(),
                reply_to_id,
                attachments,
            }))
            .await?
        {
            server_envelope::Payload::SendMessage(resp) => resp.message.ok_or_else(|| {
                ClientError::UnexpectedResponse("SendMessageResponse missing message".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SendMessageResponse, got {other:?}"
            ))),
        }
    }

    /// Fetches a page of a text channel's messages, oldest first.
    pub async fn list_messages(
        &mut self,
        channel_id: impl Into<String>,
        page: MessagePage,
        limit: u32,
    ) -> Result<ListMessagesResponse, ClientError> {
        let mut request = ListMessagesRequest {
            channel_id: channel_id.into(),
            limit,
            ..Default::default()
        };
        match page {
            MessagePage::Newest => {}
            MessagePage::Before(id) => request.before_message_id = Some(id),
            MessagePage::After(id) => request.after_message_id = Some(id),
            MessagePage::Around(id) => request.around_message_id = Some(id),
        }
        match self
            .request(client_envelope::Payload::ListMessages(request))
            .await?
        {
            server_envelope::Payload::ListMessages(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListMessagesResponse, got {other:?}"
            ))),
        }
    }

    /// Finds the messages that have every word of `query`, newest first, in all text channels.
    /// Pass the last message found so far as `before_message_id` for the next page.
    pub async fn search_messages(
        &mut self,
        query: impl Into<String>,
        before_message_id: Option<String>,
        limit: u32,
    ) -> Result<SearchMessagesResponse, ClientError> {
        match self
            .request(client_envelope::Payload::SearchMessages(
                SearchMessagesRequest {
                    query: query.into(),
                    before_message_id,
                    limit,
                },
            ))
            .await?
        {
            server_envelope::Payload::SearchMessages(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SearchMessagesResponse, got {other:?}"
            ))),
        }
    }

    /// Edits the text content of an existing message authored by the authenticated user.
    pub async fn edit_message(
        &mut self,
        message_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<ChatMessage, ClientError> {
        match self
            .request(client_envelope::Payload::EditMessage(EditMessageRequest {
                message_id: message_id.into(),
                content: content.into(),
            }))
            .await?
        {
            server_envelope::Payload::EditMessage(resp) => resp.message.ok_or_else(|| {
                ClientError::UnexpectedResponse("EditMessageResponse missing message".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected EditMessageResponse, got {other:?}"
            ))),
        }
    }

    /// Soft-deletes a message (allowed for the message author, Admins, and Owners).
    pub async fn delete_message(
        &mut self,
        message_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::DeleteMessage(
                DeleteMessageRequest {
                    message_id: message_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::DeleteMessage(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected DeleteMessageResponse, got {other:?}"
            ))),
        }
    }

    /// Toggles an emoji reaction on a message and returns the updated grouped reaction list.
    pub async fn toggle_reaction(
        &mut self,
        message_id: impl Into<String>,
        emoji: impl Into<String>,
    ) -> Result<Vec<ReactionSummary>, ClientError> {
        match self
            .request(client_envelope::Payload::ToggleReaction(
                ToggleReactionRequest {
                    message_id: message_id.into(),
                    emoji: emoji.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::ToggleReaction(resp) => Ok(resp.reactions),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ToggleReactionResponse, got {other:?}"
            ))),
        }
    }

    /// Advances the authenticated user's read marker for a text channel.
    pub async fn mark_read(
        &mut self,
        channel_id: impl Into<String>,
        last_read_message_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::MarkRead(MarkReadRequest {
                channel_id: channel_id.into(),
                last_read_message_id: last_read_message_id.into(),
            }))
            .await?
        {
            server_envelope::Payload::MarkRead(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected MarkReadResponse, got {other:?}"
            ))),
        }
    }
}
