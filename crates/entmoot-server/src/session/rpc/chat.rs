//! Chat requests: messages, searches, reactions and read markers. Changes are broadcast to every
//! client as [`ChatEvent`]s.

use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    ChatEvent, DeleteMessageRequest, DeleteMessageResponse, EditMessageRequest,
    EditMessageResponse, ListMessagesRequest, MarkReadRequest, MarkReadResponse, MessageDeleted,
    ReactionsUpdated, SearchMessagesRequest, SearchMessagesResponse, SendMessageRequest,
    SendMessageResponse, ToggleReactionRequest, ToggleReactionResponse, chat_event,
};
use tracing::warn;

use super::{RpcCtx, error_payload};
use crate::attachments::resolve_attachments;
use crate::db::{ChatDbError, HistoryPage};

impl RpcCtx<'_> {
    pub(super) async fn send_message(&self, req: SendMessageRequest) -> Reply {
        let state = self.state;
        // Keeps the attached blobs from being swept before the message refers to them.
        let pin = if req.attachments.is_empty() {
            None
        } else {
            Some(state.blobs.pin().await)
        };
        let created = match resolve_attachments(&state.blobs, &state.db, &req.attachments).await {
            Ok(attachments) => {
                state
                    .db
                    .create_message(
                        &req.channel_id,
                        &self.user.id,
                        &req.content,
                        req.reply_to_id.as_deref(),
                        &attachments,
                    )
                    .await
            }
            Err(e) => Err(e),
        };
        drop(pin);
        match created {
            Ok(msg) => {
                self.broadcast(chat_event::Event::MessageCreated(msg.clone()));
                Reply::SendMessage(SendMessageResponse { message: Some(msg) })
            }
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn list_messages(&self, req: ListMessagesRequest) -> Reply {
        let id = |field: &Option<String>| field.clone().filter(|id| !id.is_empty());
        let (around, after, before) = (
            id(&req.around_message_id),
            id(&req.after_message_id),
            id(&req.before_message_id),
        );
        let page = match (&around, &after, &before) {
            (Some(id), _, _) => HistoryPage::Around(id),
            (_, Some(id), _) => HistoryPage::After(id),
            (_, _, Some(id)) => HistoryPage::Before(id),
            _ => HistoryPage::Newest,
        };
        match self
            .state
            .db
            .list_messages(&req.channel_id, page, req.limit)
            .await
        {
            Ok(history) => Reply::ListMessages(history),
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn search_messages(&self, req: SearchMessagesRequest) -> Reply {
        match self
            .state
            .db
            .search_messages(&req.query, req.before_message_id.as_deref(), req.limit)
            .await
        {
            Ok((messages, has_more)) => {
                Reply::SearchMessages(SearchMessagesResponse { messages, has_more })
            }
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn edit_message(&self, req: EditMessageRequest) -> Reply {
        match self
            .state
            .db
            .edit_message(&req.message_id, &self.user.id, &req.content)
            .await
        {
            Ok(msg) => {
                self.broadcast(chat_event::Event::MessageEdited(msg.clone()));
                Reply::EditMessage(EditMessageResponse { message: Some(msg) })
            }
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn delete_message(&self, req: DeleteMessageRequest) -> Reply {
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        match self
            .state
            .db
            .delete_message(&req.message_id, &self.user.id, role)
            .await
        {
            Ok(channel_id) => {
                self.broadcast(chat_event::Event::MessageDeleted(MessageDeleted {
                    message_id: req.message_id,
                    channel_id,
                }));
                Reply::DeleteMessage(DeleteMessageResponse {})
            }
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn toggle_reaction(&self, req: ToggleReactionRequest) -> Reply {
        match self
            .state
            .db
            .toggle_reaction(&req.message_id, &self.user.id, &req.emoji)
            .await
        {
            Ok((channel_id, reactions)) => {
                self.broadcast(chat_event::Event::ReactionsUpdated(ReactionsUpdated {
                    message_id: req.message_id.clone(),
                    channel_id: channel_id.clone(),
                    reactions: reactions.clone(),
                }));
                Reply::ToggleReaction(ToggleReactionResponse {
                    message_id: req.message_id,
                    channel_id,
                    reactions,
                })
            }
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    pub(super) async fn mark_read(&self, req: MarkReadRequest) -> Reply {
        match self
            .state
            .db
            .mark_read(&self.user.id, &req.channel_id, &req.last_read_message_id)
            .await
        {
            Ok(()) => Reply::MarkRead(MarkReadResponse {}),
            Err(e) => chat_db_err_payload(&self.user.id, e),
        }
    }

    /// Pushes `event` to every connected client, this one included.
    fn broadcast(&self, event: chat_event::Event) {
        // No subscribers simply means nobody is connected.
        let _ = self.state.chat_tx.send(ChatEvent { event: Some(event) });
    }
}

fn chat_db_err_payload(user_id: &str, err: ChatDbError) -> Reply {
    match err {
        ChatDbError::NotFound(msg) => error_payload("NOT_FOUND", msg),
        ChatDbError::Forbidden(msg) => {
            warn!(%user_id, reason = msg, "refused unauthorized chat action");
            error_payload("FORBIDDEN", msg)
        }
        ChatDbError::InvalidArgument(msg) => error_payload("INVALID_ARGUMENT", msg),
        ChatDbError::Sqlx(e) => {
            warn!(%user_id, error = %e, "SQLite chat query error");
            error_payload("INTERNAL", "internal database error")
        }
        ChatDbError::Internal(e) => {
            warn!(%user_id, error = %e, "chat storage error");
            error_payload("INTERNAL", "internal storage error")
        }
    }
}
