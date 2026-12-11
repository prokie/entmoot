//! Blob image metadata and reference queries used by uploads and garbage collection.

use std::collections::HashSet;

use sqlx::Row;

use super::Database;

/// What an uploaded image blob is (see `images::inspect_image`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobImageRow {
    /// The image's MIME type.
    pub mime_type: String,
    /// Displayed width.
    pub width: u32,
    /// Displayed height.
    pub height: u32,
    /// Hash of its WebP thumbnail blob, if one could be made.
    pub thumb_hash: Option<String>,
}

impl Database {
    /// What the image blob `blob_hash` is, or `None` if it is not an image or was never
    /// inspected.
    pub async fn blob_image(&self, blob_hash: &str) -> Result<Option<BlobImageRow>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT mime_type, width, height, thumb_hash FROM blob_images WHERE blob_hash = ?1",
        )
        .bind(blob_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| {
            let width: i64 = r.get("width");
            let height: i64 = r.get("height");
            BlobImageRow {
                mime_type: r.get("mime_type"),
                width: width.clamp(0, i64::from(u32::MAX)) as u32,
                height: height.clamp(0, i64::from(u32::MAX)) as u32,
                thumb_hash: r.get("thumb_hash"),
            }
        }))
    }

    /// Hashes of every blob that a message attaches (files and their thumbnails), a user's
    /// avatar, the server's avatar, or a soundboard clip.
    pub async fn referenced_blob_hashes(&self) -> Result<HashSet<String>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT blob_hash AS hash FROM attachments \
             UNION SELECT thumb_hash FROM attachments WHERE thumb_hash IS NOT NULL \
             UNION SELECT avatar_blob_hash FROM users WHERE avatar_blob_hash IS NOT NULL \
             UNION SELECT avatar_blob_hash FROM server_metadata WHERE avatar_blob_hash IS NOT NULL \
             UNION SELECT blob_hash FROM soundboard_sounds",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| r.get("hash")).collect())
    }

    /// `(image blob, thumbnail blob)` for every recorded image that has a thumbnail.
    pub async fn image_thumbnails(&self) -> Result<Vec<(String, String)>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT blob_hash, thumb_hash FROM blob_images WHERE thumb_hash IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("blob_hash"), r.get("thumb_hash")))
            .collect())
    }

    /// Removes what is recorded about the image blobs `blob_hashes`, before they are deleted.
    pub async fn forget_blob_images(&self, blob_hashes: &[String]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for hash in blob_hashes {
            sqlx::query("DELETE FROM blob_images WHERE blob_hash = ?1")
                .bind(hash)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }

    /// Records what the image blob `blob_hash` is; a record made meanwhile is kept.
    pub async fn insert_blob_image(
        &self,
        blob_hash: &str,
        image: &BlobImageRow,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT OR IGNORE INTO blob_images (blob_hash, mime_type, width, height, thumb_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(blob_hash)
        .bind(&image.mime_type)
        .bind(i64::from(image.width))
        .bind(i64::from(image.height))
        .bind(&image.thumb_hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
