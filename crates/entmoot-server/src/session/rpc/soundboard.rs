//! Soundboard RPCs: adding, renaming, re-emojiing and deleting clips, and playing clips to the caller's voice
//! room.

use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    CreateSoundboardSoundRequest, CreateSoundboardSoundResponse, DeleteSoundboardSoundRequest,
    DeleteSoundboardSoundResponse, PlaySoundboardSoundRequest, PlaySoundboardSoundResponse,
    RenameSoundboardSoundRequest, RenameSoundboardSoundResponse, SetSoundboardSoundEmojiRequest,
    SetSoundboardSoundEmojiResponse,
};
use tracing::{info, warn};

use super::{RpcCtx, db_err_payload, error_payload};
use crate::soundboard::SoundboardError;

impl RpcCtx<'_> {
    pub(super) async fn create_soundboard_sound(&self, req: CreateSoundboardSoundRequest) -> Reply {
        if let Err(reply) = self.current_role().await {
            return *reply;
        }
        match self
            .state
            .soundboard
            .create(
                &self.state.blobs,
                &req.name,
                &req.emoji,
                &req.blob_hash,
                &self.user.id,
            )
            .await
        {
            Ok(sound) => {
                info!(
                    user_id = %self.user.id,
                    sound_id = %sound.id,
                    name = %sound.name,
                    emoji = %sound.emoji,
                    duration_ms = sound.duration_ms,
                    "created soundboard sound"
                );
                Reply::CreateSoundboardSound(CreateSoundboardSoundResponse {
                    sound: Some(sound.to_wire()),
                })
            }
            Err(e) => soundboard_error_reply(&self.user.id, "create soundboard sound", e),
        }
    }

    pub(super) async fn rename_soundboard_sound(&self, req: RenameSoundboardSoundRequest) -> Reply {
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        match self
            .state
            .soundboard
            .rename(&req.sound_id, &req.name, &self.user.id, role)
            .await
        {
            Ok(sound) => {
                info!(
                    user_id = %self.user.id,
                    sound_id = %sound.id,
                    name = %sound.name,
                    "renamed soundboard sound"
                );
                Reply::RenameSoundboardSound(RenameSoundboardSoundResponse {
                    sound: Some(sound.to_wire()),
                })
            }
            Err(e) => soundboard_error_reply(&self.user.id, "rename soundboard sound", e),
        }
    }

    pub(super) async fn set_soundboard_sound_emoji(
        &self,
        req: SetSoundboardSoundEmojiRequest,
    ) -> Reply {
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        match self
            .state
            .soundboard
            .set_emoji(&req.sound_id, &req.emoji, &self.user.id, role)
            .await
        {
            Ok(sound) => {
                info!(
                    user_id = %self.user.id,
                    sound_id = %sound.id,
                    emoji = %sound.emoji,
                    "set soundboard sound emoji"
                );
                Reply::SetSoundboardSoundEmoji(SetSoundboardSoundEmojiResponse {
                    sound: Some(sound.to_wire()),
                })
            }
            Err(e) => soundboard_error_reply(&self.user.id, "set soundboard sound emoji", e),
        }
    }

    pub(super) async fn delete_soundboard_sound(&self, req: DeleteSoundboardSoundRequest) -> Reply {
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        match self
            .state
            .soundboard
            .delete(&req.sound_id, &self.user.id, role)
            .await
        {
            Ok(sound) => {
                info!(
                    user_id = %self.user.id,
                    sound_id = %sound.id,
                    name = %sound.name,
                    "deleted soundboard sound"
                );
                Reply::DeleteSoundboardSound(DeleteSoundboardSoundResponse {})
            }
            Err(e) => soundboard_error_reply(&self.user.id, "delete soundboard sound", e),
        }
    }

    pub(super) async fn play_soundboard_sound(&self, req: PlaySoundboardSoundRequest) -> Reply {
        if let Err(reply) = self.current_role().await {
            return *reply;
        }
        let sound = match self.state.db.find_soundboard_sound(&req.sound_id).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                warn!(
                    user_id = %self.user.id,
                    sound_id = %req.sound_id,
                    "refused soundboard play for unknown sound"
                );
                return error_payload("NOT_FOUND", "soundboard clip not found");
            }
            Err(e) => return db_err_payload(&self.user.id, "find soundboard sound", e),
        };

        if self
            .state
            .sfu
            .broadcast_soundboard_played(&self.user.id, self.connection_id, &sound.id)
            .await
            .is_none()
        {
            warn!(
                user_id = %self.user.id,
                sound_id = %sound.id,
                "refused soundboard play while user is not in voice"
            );
            return error_payload(
                "FAILED_PRECONDITION",
                "join a voice channel to play soundboard clips",
            );
        }

        Reply::PlaySoundboardSound(PlaySoundboardSoundResponse {})
    }
}

fn soundboard_error_reply(user_id: &str, op: &'static str, err: SoundboardError) -> Reply {
    match err {
        SoundboardError::NotFound => error_payload("NOT_FOUND", "soundboard clip not found"),
        SoundboardError::Forbidden => {
            warn!(%user_id, op, "refused soundboard change without permission");
            error_payload(
                "FORBIDDEN",
                "only the uploader or an Admin/Owner can change this sound",
            )
        }
        SoundboardError::InvalidArgument(msg) => error_payload("INVALID_ARGUMENT", msg),
        SoundboardError::NotUploaded => {
            error_payload("NOT_FOUND", "uploaded audio blob not found on server")
        }
        SoundboardError::LimitReached => error_payload(
            "RESOURCE_EXHAUSTED",
            "server soundboard has reached its maximum number of clips",
        ),
        SoundboardError::Internal(msg) => {
            warn!(%user_id, op, error = %msg, "soundboard operation failed");
            error_payload("INTERNAL", "internal server error")
        }
    }
}
