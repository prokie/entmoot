//! Files attached to messages: uploaded blobs, with their MIME type and, for images, their size
//! and thumbnail.

use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::NewAttachment;
use tracing::{debug, error, warn};

use crate::blobs::BlobStore;
use crate::db::{AttachmentDraft, BlobImageRow, ChatDbError, Database};
use crate::images;

/// Most files one message can attach.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;
/// Longest attachment file name, in characters.
pub const MAX_FILENAME_CHARS: usize = 255;

/// Works out, once per blob, whether an uploaded blob is an image, and if so records its type
/// and size and stores its thumbnail. Failures are logged; the upload still counts.
pub async fn inspect_upload(blobs: &BlobStore, db: &Database, hash: &BlobHash) {
    let key = hash.to_string();
    match db.blob_image(&key).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => {
            warn!(%hash, error = %e, "failed to look up image info of an upload");
            return;
        }
    }
    let path = blobs.path(hash);
    let info = match tokio::task::spawn_blocking(move || images::inspect_image(&path)).await {
        Ok(Some(info)) => info,
        Ok(None) => return,
        Err(e) => {
            error!(%hash, error = %e, "image inspection panicked");
            return;
        }
    };
    let thumb_hash = match info.thumbnail {
        Some(thumbnail) => match blobs.store_bytes(&thumbnail).await {
            Ok(Some(thumb)) => Some(thumb.to_string()),
            Ok(None) => {
                warn!(%hash, "no room under the blob quota for a thumbnail");
                None
            }
            Err(e) => {
                warn!(%hash, error = %e, "failed to store a thumbnail");
                None
            }
        },
        None => {
            debug!(%hash, "uploaded image could not be decoded; no thumbnail");
            None
        }
    };
    let row = BlobImageRow {
        mime_type: info.mime_type.to_string(),
        width: info.width,
        height: info.height,
        thumb_hash,
    };
    debug!(
        %hash,
        mime_type = %row.mime_type,
        width = row.width,
        height = row.height,
        thumbnail = ?row.thumb_hash,
        "inspected uploaded image"
    );
    if let Err(e) = db.insert_blob_image(&key, &row).await {
        warn!(%hash, error = %e, "failed to record image info of an upload");
    }
}

/// Checks the files a new message attaches, which must have been uploaded, and works out what
/// each one is.
pub async fn resolve_attachments(
    blobs: &BlobStore,
    db: &Database,
    attachments: &[NewAttachment],
) -> Result<Vec<AttachmentDraft>, ChatDbError> {
    if attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(ChatDbError::InvalidArgument(format!(
            "a message can attach at most {MAX_ATTACHMENTS_PER_MESSAGE} files"
        )));
    }
    let mut drafts = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let hash = BlobHash::parse(&attachment.blake3_hash)
            .map_err(|e| ChatDbError::InvalidArgument(format!("attachment: {e}")))?;
        let size_bytes = blobs
            .size_of(&hash)
            .await
            .map_err(|e| ChatDbError::Internal(format!("blob store: {e}")))?
            .ok_or(ChatDbError::NotFound("an attached file was not uploaded"))?;
        let image = db.blob_image(&attachment.blake3_hash).await?;
        let filename = clean_filename(&attachment.filename);
        let mime_type = match &image {
            Some(image) => image.mime_type.clone(),
            None => non_image_mime_type(&filename),
        };
        drafts.push(AttachmentDraft {
            blob_hash: hash.to_string(),
            filename,
            mime_type,
            size_bytes,
            image,
        });
    }
    Ok(drafts)
}

/// The last component of `raw`, without control characters and at most [`MAX_FILENAME_CHARS`]
/// long, or `file` if nothing usable is left.
fn clean_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_FILENAME_CHARS)
        .collect();
    match cleaned.trim() {
        "" | "." | ".." => "file".to_string(),
        name => name.to_string(),
    }
}

/// MIME type of a file that is not a decodable image, from its name. A name that claims an
/// image type gets `application/octet-stream`: only files the server decoded are images.
fn non_image_mime_type(filename: &str) -> String {
    let guess = mime_guess::from_path(filename).first_or_octet_stream();
    if guess.type_() == mime_guess::mime::IMAGE {
        mime_guess::mime::APPLICATION_OCTET_STREAM.to_string()
    } else {
        guess.essence_str().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_lose_directories_and_control_characters() {
        assert_eq!(clean_filename("clip.mp4"), "clip.mp4");
        assert_eq!(clean_filename("../../etc/passwd"), "passwd");
        assert_eq!(clean_filename(r"C:\Users\me\photo.jpg"), "photo.jpg");
        assert_eq!(clean_filename("bad\nname\t.txt"), "badname.txt");
        for empty in ["", "   ", "dir/", "..", "\u{7}"] {
            assert_eq!(clean_filename(empty), "file", "{empty:?}");
        }
        assert_eq!(
            clean_filename(&"é".repeat(300)).chars().count(),
            MAX_FILENAME_CHARS
        );
    }

    #[test]
    fn only_decoded_images_get_image_mime_types() {
        assert_eq!(non_image_mime_type("notes.txt"), "text/plain");
        assert_eq!(non_image_mime_type("clip.mp4"), "video/mp4");
        assert_eq!(
            non_image_mime_type("no-extension"),
            "application/octet-stream"
        );
        assert_eq!(non_image_mime_type("fake.png"), "application/octet-stream");
        assert_eq!(
            non_image_mime_type("drawing.svg"),
            "application/octet-stream"
        );
    }
}
