//! Member avatars: the server makes each one from an uploaded image, as a small square WebP
//! (see [`images::make_avatar`]), so every client downloads little.

use entmoot_proto::blob::BlobHash;
use tracing::error;

use crate::blobs::BlobStore;
use crate::db::{AvatarRow, Database};
use crate::images;

/// Why [`set_avatar`] failed.
#[derive(Debug)]
pub enum AvatarError {
    /// The image hash is malformed.
    InvalidHash(String),
    /// The image was not uploaded (or was deleted since).
    NotUploaded,
    /// The upload is not a PNG, JPEG, GIF or WebP image the server could decode.
    NotAnImage,
    /// The blob quota leaves no room for the avatar.
    QuotaExceeded,
    /// Storage failed.
    Internal(String),
}

impl From<sqlx::Error> for AvatarError {
    fn from(value: sqlx::Error) -> Self {
        Self::Internal(format!("database: {value}"))
    }
}

impl From<std::io::Error> for AvatarError {
    fn from(value: std::io::Error) -> Self {
        Self::Internal(format!("blob store: {value}"))
    }
}

/// What [`set_avatar`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarChange {
    /// The member's avatar now.
    pub avatar_hash: Option<String>,
    /// Whether it differs from before.
    pub changed: bool,
}

/// Sets the avatar of `user_id` to one made from the uploaded image `image_hash`, or removes it
/// when that is `None`. Setting the image the current avatar was made from changes nothing,
/// even if the image itself has since been deleted.
pub async fn set_avatar(
    blobs: &BlobStore,
    db: &Database,
    user_id: &str,
    image_hash: Option<&str>,
) -> Result<AvatarChange, AvatarError> {
    let current = db.avatar(user_id).await?;
    let (next, change) = resolve_avatar_change(blobs, current, image_hash).await?;
    if let Some(row) = next {
        db.set_avatar(user_id, &row).await?;
    }
    Ok(change)
}

/// Sets the server's avatar to one made from the uploaded image `image_hash`, or removes it when
/// that is `None`. Setting the image the current server avatar was made from changes nothing,
/// even if the image itself has since been deleted.
pub async fn set_server_avatar(
    blobs: &BlobStore,
    db: &Database,
    image_hash: Option<&str>,
) -> Result<AvatarChange, AvatarError> {
    let current = db.server_avatar().await?;
    let (next, change) = resolve_avatar_change(blobs, current, image_hash).await?;
    if let Some(row) = next {
        db.set_server_avatar(&row).await?;
    }
    Ok(change)
}

/// Computes the next [`AvatarRow`] (or `None` if nothing in storage needs to change) and the
/// resulting [`AvatarChange`].
async fn resolve_avatar_change(
    blobs: &BlobStore,
    current: AvatarRow,
    image_hash: Option<&str>,
) -> Result<(Option<AvatarRow>, AvatarChange), AvatarError> {
    let Some(image_hash) = image_hash else {
        let next = (current != AvatarRow::default()).then(AvatarRow::default);
        return Ok((
            next,
            AvatarChange {
                changed: current.avatar_hash.is_some(),
                avatar_hash: None,
            },
        ));
    };

    let source =
        BlobHash::parse(image_hash).map_err(|e| AvatarError::InvalidHash(e.to_string()))?;
    let source_key = source.to_string();
    if current.source_hash.as_deref() == Some(source_key.as_str()) && current.avatar_hash.is_some()
    {
        return Ok((
            None,
            AvatarChange {
                avatar_hash: current.avatar_hash,
                changed: false,
            },
        ));
    }

    // Counts as just uploaded, so the sweeper leaves it alone while it is read.
    if blobs.claim(&source).await?.is_none() {
        return Err(AvatarError::NotUploaded);
    }
    let path = blobs.path(&source);
    let webp = match tokio::task::spawn_blocking(move || images::make_avatar(&path)).await {
        Ok(Some(webp)) => webp,
        Ok(None) => return Err(AvatarError::NotAnImage),
        Err(e) => {
            error!(%source, error = %e, "avatar making panicked");
            return Err(AvatarError::Internal("avatar making failed".into()));
        }
    };
    // Stored or claimed just now, so it is not swept before the caller refers to it below.
    let avatar = blobs
        .store_bytes(&webp)
        .await?
        .ok_or(AvatarError::QuotaExceeded)?
        .to_string();
    let changed = current.avatar_hash.as_deref() != Some(avatar.as_str());
    Ok((
        Some(AvatarRow {
            avatar_hash: Some(avatar.clone()),
            source_hash: Some(source_key),
        }),
        AvatarChange {
            avatar_hash: Some(avatar),
            changed,
        },
    ))
}
