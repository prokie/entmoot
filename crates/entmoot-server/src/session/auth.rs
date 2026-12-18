//! The handshake: protocol check, Ed25519 challenge, registration by invite, and the initial
//! snapshot a client starts from.

use ed25519_dalek::{Signature, VerifyingKey};
use entmoot_net::framing::{
    FramingError, MAX_HANDSHAKE_FRAME_BYTES, read_proto_with_limit, write_proto,
};
use entmoot_proto::auth::{AUTH_NONCE_LEN, build_auth_signing_payload};
use entmoot_proto::wire::{
    AuthError, AuthErrorCode, AuthSuccess, ChannelInfo, ClientAuth, ClientCapabilities,
    ClientHello, ServerAuthResponse, ServerChallenge, SoundboardSoundInfo, VideoCodec,
    server_auth_response,
};
use entmoot_proto::{BULK_ATTACH_TOKEN_LEN, PROTOCOL_VERSION, is_valid_display_name};
use rand::Rng;
use tokio::sync::{oneshot, watch};
use tracing::warn;

use super::events::{PresenceFeed, VoiceChannelFeed};
use super::{PendingBulkAttach, ServerState, build_user_list};
use crate::db::UserRow;

/// A user who passed the handshake, plus their subscriptions to the changes after the snapshot
/// they were sent.
pub(super) struct Authenticated {
    pub(super) user: UserRow,
    pub(super) capabilities: Option<ClientCapabilities>,
    pub(super) voice_channels: VoiceChannelFeed,
    pub(super) presence: PresenceFeed,
    /// Channel list changes after the channels sent in `AuthSuccess`.
    pub(super) channels_rx: watch::Receiver<Vec<ChannelInfo>>,
    /// Soundboard list changes after the sounds sent in `AuthSuccess`.
    pub(super) soundboard_rx: watch::Receiver<Vec<SoundboardSoundInfo>>,
    /// Server avatar changes after the hash sent in `AuthSuccess`.
    pub(super) server_avatar_rx: watch::Receiver<Option<String>>,
    /// One-time token registered for this session's bulk (`entmoot-bulk/1`) connection.
    pub(super) bulk_token: [u8; BULK_ATTACH_TOKEN_LEN],
    /// Receives the attached bulk connection and readiness ack sender once accepted.
    pub(super) bulk_rx: oneshot::Receiver<(quinn::Connection, oneshot::Sender<()>)>,
}

/// Runs the handshake on the control stream. Returns `None` if the client was refused, after
/// telling it why.
pub(super) async fn authenticate(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    state: &ServerState,
) -> Result<Option<Authenticated>, FramingError> {
    let hello: ClientHello = read_proto_with_limit(recv, MAX_HANDSHAKE_FRAME_BYTES).await?;
    if hello.protocol_version != PROTOCOL_VERSION {
        send_auth_err(
            send,
            AuthErrorCode::AuthErrorProtocolMismatch,
            format!(
                "unsupported protocol version {} (server expects {PROTOCOL_VERSION})",
                hello.protocol_version
            ),
        )
        .await?;
        return Ok(None);
    }
    let capabilities = sanitize_capabilities(hello.capabilities);

    let mut nonce = [0u8; AUTH_NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);

    write_proto(
        send,
        &ServerChallenge {
            protocol_version: PROTOCOL_VERSION,
            server_name: state.server_name.clone(),
            nonce: nonce.to_vec(),
        },
    )
    .await?;

    let auth: ClientAuth = read_proto_with_limit(recv, MAX_HANDSHAKE_FRAME_BYTES).await?;

    // 1. Validate Ed25519 public key and channel-bound challenge signature.
    let pk_bytes: [u8; 32] = match auth.public_key.as_slice().try_into() {
        Ok(b) => b,
        Err(_) => {
            send_auth_err(
                send,
                AuthErrorCode::AuthErrorInvalidSignature,
                "public key must be 32 bytes (Ed25519)",
            )
            .await?;
            return Ok(None);
        }
    };
    let sig_bytes: [u8; 64] = match auth.signature.as_slice().try_into() {
        Ok(b) => b,
        Err(_) => {
            send_auth_err(
                send,
                AuthErrorCode::AuthErrorInvalidSignature,
                "signature must be 64 bytes (Ed25519)",
            )
            .await?;
            return Ok(None);
        }
    };

    let verifying_key = match VerifyingKey::from_bytes(&pk_bytes) {
        Ok(k) => k,
        Err(_) => {
            send_auth_err(
                send,
                AuthErrorCode::AuthErrorInvalidSignature,
                "malformed Ed25519 public key",
            )
            .await?;
            return Ok(None);
        }
    };
    let signature = Signature::from_bytes(&sig_bytes);
    let expected_payload = build_auth_signing_payload(&nonce, &state.fingerprint);
    if verifying_key
        .verify_strict(&expected_payload, &signature)
        .is_err()
    {
        send_auth_err(
            send,
            AuthErrorCode::AuthErrorInvalidSignature,
            "Ed25519 challenge signature verification failed",
        )
        .await?;
        return Ok(None);
    }

    // 2. Lookup returning user or register new key via invite code.
    let display_name = auth.display_name.trim();
    let user = match state.db.find_user_by_pubkey(&pk_bytes).await {
        Ok(Some(mut existing)) => {
            if !display_name.is_empty() && display_name != existing.display_name {
                if !is_valid_display_name(display_name) {
                    send_auth_err(
                        send,
                        AuthErrorCode::AuthErrorInvalidDisplayName,
                        "display name must be 1..=32 characters",
                    )
                    .await?;
                    return Ok(None);
                }
                if let Err(e) = state
                    .db
                    .update_display_name(&existing.id, display_name)
                    .await
                {
                    warn!(error = %e, "failed to update display name");
                } else {
                    existing.display_name = display_name.to_string();
                }
            }
            existing
        }
        Ok(None) => {
            let Some(invite_code) = auth.invite_code.as_deref() else {
                send_auth_err(
                    send,
                    AuthErrorCode::AuthErrorInviteRequired,
                    "joining the server requires a valid invite code",
                )
                .await?;
                return Ok(None);
            };
            if !is_valid_display_name(display_name) {
                send_auth_err(
                    send,
                    AuthErrorCode::AuthErrorInvalidDisplayName,
                    "display name must be 1..=32 characters",
                )
                .await?;
                return Ok(None);
            }

            match state
                .db
                .register_user_with_invite(&pk_bytes, display_name, invite_code)
                .await
            {
                Ok(Ok(new_user)) => new_user,
                Ok(Err(code)) => {
                    warn!(?code, "refused to register a new key");
                    send_auth_err(send, code, auth_error_message(code)).await?;
                    return Ok(None);
                }
                Err(e) => {
                    warn!(error = %e, "database error registering user");
                    send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
                    return Ok(None);
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "database error looking up user");
            send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
            return Ok(None);
        }
    };

    // 3. Build initial snapshot (channels + user roster with live presence). Subscribe to channel
    // changes first so none falls between the snapshot and the subscription.
    let channels_rx = state.channels.subscribe();
    let channels = match state.db.list_channels().await {
        Ok(c) => c.into_iter().map(|ch| ch.to_wire()).collect(),
        Err(e) => {
            warn!(error = %e, "failed to list channels for auth response");
            send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
            return Ok(None);
        }
    };

    // Subscribe before reading the member list so no presence change falls between the two.
    let presence_rx = state.roster.subscribe();
    let users = match build_user_list(state, Some(&user.id)).await {
        Ok(u) => u,
        Err(e) => {
            warn!(error = %e, "failed to list users for auth response");
            send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
            return Ok(None);
        }
    };

    let read_states = match state.db.list_read_states(&user.id).await {
        Ok(rs) => rs,
        Err(e) => {
            warn!(error = %e, "failed to list read states for auth response");
            Vec::new()
        }
    };

    let members = users.iter().map(|u| u.id.clone()).collect();
    let (voice_channels_rx, voice_channels) = state.sfu.subscribe_voice_channels().await;
    let occupied = voice_channels
        .iter()
        .map(|c| c.channel_id.clone())
        .collect();

    let mut server_avatar_rx = state.server_avatar_tx.subscribe();
    let server_avatar_hash = server_avatar_rx.borrow_and_update().clone();

    let soundboard_rx = state.soundboard.subscribe();
    let soundboard_sounds = match state.db.list_soundboard_sounds().await {
        Ok(s) => s.into_iter().map(|row| row.to_wire()).collect(),
        Err(e) => {
            warn!(error = %e, "failed to list soundboard sounds for auth response");
            Vec::new()
        }
    };

    let mut bulk_token = [0u8; BULK_ATTACH_TOKEN_LEN];
    rand::rng().fill_bytes(&mut bulk_token);
    let (bulk_tx, bulk_rx) = oneshot::channel();
    state
        .pending_bulk
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            bulk_token,
            PendingBulkAttach {
                user_id: user.id.clone(),
                tx: bulk_tx,
            },
        );

    if let Err(e) = write_proto(
        send,
        &ServerAuthResponse {
            result: Some(server_auth_response::Result::Ok(Box::new(AuthSuccess {
                self_user: Some(user.to_wire(true)),
                server_name: state.server_name.clone(),
                channels,
                users,
                read_states,
                voice_channels,
                server_avatar_hash,
                soundboard_sounds,
                bulk_token: Some(bulk_token.to_vec()),
            }))),
        },
    )
    .await
    {
        state
            .pending_bulk
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&bulk_token);
        return Err(e);
    }

    Ok(Some(Authenticated {
        user,
        capabilities,
        voice_channels: VoiceChannelFeed {
            rx: voice_channels_rx,
            occupied,
        },
        presence: PresenceFeed {
            rx: presence_rx,
            members,
        },
        channels_rx,
        soundboard_rx,
        server_avatar_rx,
        bulk_token,
        bulk_rx,
    }))
}

async fn send_auth_err(
    send: &mut quinn::SendStream,
    code: AuthErrorCode,
    message: impl Into<String>,
) -> Result<(), FramingError> {
    write_proto(
        send,
        &ServerAuthResponse {
            result: Some(server_auth_response::Result::Err(AuthError {
                code: code as i32,
                message: message.into(),
            })),
        },
    )
    .await
}

/// Filters and deduplicates a client's advertised codec lists so untrusted handshakes cannot
/// bloat relayed `VoiceParticipant` snapshots with duplicates or unknown enum values.
fn sanitize_capabilities(caps: Option<ClientCapabilities>) -> Option<ClientCapabilities> {
    let caps = caps?;
    let dedup_codecs = |raw: Vec<i32>| -> Vec<i32> {
        let mut out = Vec::with_capacity(3);
        for value in raw {
            if VideoCodec::try_from(value).is_ok() && !out.contains(&value) {
                out.push(value);
            }
        }
        out
    };
    Some(ClientCapabilities {
        supported_video_decoders: dedup_codecs(caps.supported_video_decoders),
        supported_video_encoders: dedup_codecs(caps.supported_video_encoders),
        max_audio_bitrate_kbps: caps.max_audio_bitrate_kbps,
    })
}

fn auth_error_message(code: AuthErrorCode) -> &'static str {
    match code {
        AuthErrorCode::AuthErrorInvalidInvite => "invite code does not exist",
        AuthErrorCode::AuthErrorInviteExpired => "invite code has expired",
        AuthErrorCode::AuthErrorInviteExhausted => "invite code has no remaining uses",
        AuthErrorCode::AuthErrorBanned => "you are banned from this server",
        _ => "authentication failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_capabilities_deduplicates_and_drops_unknown_codecs() {
        assert_eq!(sanitize_capabilities(None), None);
        let cleaned = sanitize_capabilities(Some(ClientCapabilities {
            supported_video_decoders: vec![
                VideoCodec::Av1 as i32,
                99,
                VideoCodec::Av1 as i32,
                VideoCodec::H264 as i32,
                -1,
            ],
            supported_video_encoders: vec![VideoCodec::Hevc as i32, VideoCodec::Hevc as i32, 42],
            max_audio_bitrate_kbps: 510,
        }))
        .unwrap();
        assert_eq!(
            cleaned.supported_video_decoders,
            vec![VideoCodec::Av1 as i32, VideoCodec::H264 as i32]
        );
        assert_eq!(
            cleaned.supported_video_encoders,
            vec![VideoCodec::Hevc as i32]
        );
        assert_eq!(cleaned.max_audio_bitrate_kbps, 510);
    }
}
