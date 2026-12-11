//! Text chat, reactions, and read-state RPCs on [`ClientSession`].

use entmoot_proto::wire::{
    ChatMessage, DeleteMessageRequest, EditMessageRequest, ListMessagesRequest, MarkReadRequest,
    NewAttachment, ReactionSummary, SendMessageRequest, ToggleReactionRequest, client_envelope,
    server_envelope,
};

use super::{ClientError, ClientSession};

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

    /// Fetches a chronological page of messages from a text channel, optionally strictly older
    /// than `before_message_id`. Returns `(messages, has_more)`.
    pub async fn list_messages(
        &mut self,
        channel_id: impl Into<String>,
        before_message_id: Option<String>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), ClientError> {
        match self
            .request(client_envelope::Payload::ListMessages(
                ListMessagesRequest {
                    channel_id: channel_id.into(),
                    before_message_id,
                    limit,
                },
            ))
            .await?
        {
            server_envelope::Payload::ListMessages(resp) => Ok((resp.messages, resp.has_more)),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListMessagesResponse, got {other:?}"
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
