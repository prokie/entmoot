//! Local avatar and image cache initialization, avatar updates, and server blob sync.

use std::io::Cursor;
use std::path::PathBuf;

use entmoot_proto::blob::BlobHash;
use tracing::{debug, error, info, warn};

use crate::attachments::{IMAGE_CACHE_MAX_BYTES, load_cached_image_any_server, trim_image_cache};
use crate::avatar::{self, LocalAvatar};
use crate::client::ClientError;

use super::connection::Slot;
use super::{ActorState, ClientUpdate};

/// Our avatar's background work, finished.
pub(super) enum AvatarEvent {
    /// The image picked with [`super::ClientCommand::SetAvatar`] was made into our avatar, or
    /// could not be.
    Made {
        /// Which [`super::ClientCommand::SetAvatar`] it was for (see
        /// [`ActorState::avatar_request`]).
        request: u64,
        result: Result<LocalAvatar, String>,
    },
    /// Our avatar's image was uploaded to the server at `host:port`, which lacked it, or could
    /// not be.
    Uploaded {
        host: String,
        port: u16,
        hash: BlobHash,
        /// Whether the user just picked the avatar, so failures are shown.
        interactive: bool,
        result: Result<(), String>,
    },
    /// The image picked with [`super::ClientCommand::SetServerAvatar`] was made into a square
    /// PNG for `host:port`, or could not be.
    ServerMade {
        /// Which [`super::ClientCommand::SetServerAvatar`] it was for (see
        /// [`ActorState::server_avatar_request`]).
        request: u64,
        host: String,
        port: u16,
        result: Result<LocalAvatar, String>,
    },
    /// A new server avatar image was uploaded to `host:port`, or could not be.
    ServerUploaded {
        /// Which [`super::ClientCommand::SetServerAvatar`] it was for (see
        /// [`ActorState::server_avatar_request`]).
        request: u64,
        host: String,
        port: u16,
        hash: BlobHash,
        result: Result<(), String>,
    },
}

impl ActorState {
    /// Trims the local image cache in the background and loads any saved profile avatar.
    pub(super) async fn load_initial_caches(&mut self) {
        let image_cache = self.store.image_cache_dir();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = trim_image_cache(&image_cache, IMAGE_CACHE_MAX_BYTES) {
                warn!(error = %e, "failed to trim the image cache");
            }
        });
        let avatar_path = self.store.avatar_path();
        match tokio::task::spawn_blocking(move || LocalAvatar::load(&avatar_path)).await {
            Ok(Ok(Some(avatar))) => {
                self.update_tx
                    .emit(ClientUpdate::AvatarChanged(Some(avatar.image.clone())))
                    .await;
                self.avatar = Some(avatar);
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => warn!(error = %e, "failed to load our avatar"),
            Err(e) => error!(error = %e, "avatar loading task panicked"),
        }

        // Load previously cached server avatars so the server rail shows them before connecting.
        let server_hashes: Vec<(String, u16, BlobHash)> = self
            .config
            .servers
            .iter()
            .filter_map(|srv| {
                let hash = BlobHash::parse(srv.avatar_hash.as_deref()?).ok()?;
                Some((srv.host.clone(), srv.port, hash))
            })
            .collect();
        if !server_hashes.is_empty() {
            let cache_root = self.store.image_cache_dir();
            if let Ok(cached) = tokio::task::spawn_blocking(move || {
                server_hashes
                    .into_iter()
                    .filter_map(|(host, port, hash)| {
                        let image = load_cached_image_any_server(&cache_root, &hash)?;
                        Some((host, port, image))
                    })
                    .collect::<Vec<_>>()
            })
            .await
            {
                for (host, port, image) in cached {
                    self.update_tx
                        .emit(ClientUpdate::ServerAvatarCached { host, port, image })
                        .await;
                }
            }
        }
    }

    pub(super) async fn set_server_avatar(&mut self, path: Option<PathBuf>) {
        self.server_avatar_request += 1;
        let request = self.server_avatar_request;
        let Some((host, port)) = self
            .servers
            .viewed
            .as_ref()
            .map(|conn| (conn.host.clone(), conn.port))
        else {
            return;
        };
        match path {
            Some(path) => {
                let tx = self.channels.avatar_tx.clone();
                tokio::spawn(async move {
                    let result =
                        tokio::task::spawn_blocking(move || LocalAvatar::from_image_file(&path))
                            .await
                            .unwrap_or_else(|e| Err(format!("server avatar task failed: {e}")));
                    let _ = tx
                        .send(AvatarEvent::ServerMade {
                            request,
                            host,
                            port,
                            result,
                        })
                        .await;
                });
            }
            None => self.apply_server_avatar(Slot::Viewed, None, request).await,
        }
    }

    /// Sets or removes the server's avatar on the server in `slot`. If the server lacks `avatar`
    /// and it is `Some`, uploads its PNG in the background and retries once uploaded.
    async fn apply_server_avatar(&mut self, slot: Slot, avatar: Option<LocalAvatar>, request: u64) {
        let hash = avatar.as_ref().map(|a| a.hash);
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        let error = match conn.session.set_server_avatar(hash).await {
            Ok(avatar_hash) => {
                debug!(
                    server = %conn.session.server_name(),
                    ?avatar_hash,
                    "server avatar set on the server"
                );
                return;
            }
            Err(ClientError::ServerRejected { code, .. }) if code == "NOT_FOUND" => {
                if let Some(avatar) = avatar {
                    let blobs = conn.session.blob_transport();
                    let (host, port) = (conn.host.clone(), conn.port);
                    let (hash, png) = (avatar.hash, avatar.png);
                    let tx = self.channels.avatar_tx.clone();
                    debug!(
                        server = %conn.session.server_name(),
                        %hash,
                        "uploading server avatar"
                    );
                    tokio::spawn(async move {
                        let result = blobs
                            .upload(hash, png.len() as u64, Cursor::new(png), |_| {})
                            .await
                            .map(|_| ())
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(AvatarEvent::ServerUploaded {
                                request,
                                host,
                                port,
                                hash,
                                result,
                            })
                            .await;
                    });
                }
                return;
            }
            Err(e) => e.to_string(),
        };
        warn!(server = %conn.session.server_name(), %error, "failed to set server avatar");
        self.update_tx
            .emit(ClientUpdate::Error(format!(
                "Could not set the server avatar: {error}"
            )))
            .await;
    }

    pub(super) async fn set_avatar(&mut self, path: Option<PathBuf>) {
        self.avatar_request += 1;
        let request = self.avatar_request;
        match path {
            Some(path) => {
                let tx = self.channels.avatar_tx.clone();
                tokio::spawn(async move {
                    let result =
                        tokio::task::spawn_blocking(move || LocalAvatar::from_image_file(&path))
                            .await
                            .unwrap_or_else(|e| Err(format!("avatar task failed: {e}")));
                    let _ = tx.send(AvatarEvent::Made { request, result }).await;
                });
            }
            None => self.replace_avatar(None).await,
        }
    }

    /// Saves `avatar` as ours (or removes ours), tells the UI, and sets it on the servers we are
    /// connected to.
    async fn replace_avatar(&mut self, avatar: Option<LocalAvatar>) {
        let path = self.store.avatar_path();
        let save_path = path.clone();
        let save_avatar = avatar.clone();
        let saved = tokio::task::spawn_blocking(move || match save_avatar {
            Some(avatar) => avatar.save(&save_path),
            None => avatar::remove_saved(&save_path),
        })
        .await
        .unwrap_or_else(|e| {
            Err(std::io::Error::other(format!(
                "avatar save task failed: {e}"
            )))
        });
        if let Err(e) = saved {
            warn!(path = %path.display(), error = %e, "failed to save our avatar");
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Could not save your avatar: {e}"
                )))
                .await;
            return;
        }
        info!(avatar = ?avatar.as_ref().map(|a| a.hash), "avatar changed");
        self.update_tx
            .emit(ClientUpdate::AvatarChanged(
                avatar.as_ref().map(|a| a.image.clone()),
            ))
            .await;
        self.avatar = avatar;
        for slot in [Slot::Viewed, Slot::Background] {
            self.sync_avatar(slot, true, true).await;
        }
    }

    /// Sets our avatar on the server just connected to in `slot`, unless neither it nor we
    /// have one.
    pub(super) async fn sync_avatar_on_connect(&mut self, slot: Slot) {
        let server_has_one = self
            .servers
            .get_mut(slot)
            .is_some_and(|conn| conn.session.self_user().avatar_hash.is_some());
        if self.avatar.is_some() || server_has_one {
            self.sync_avatar(slot, false, true).await;
        }
    }

    /// Sets our avatar (or its absence) on the server in `slot`. If the server lacks the image
    /// and `may_upload`, uploads it in the background and tries again once it is there.
    /// Failures are logged, and shown if the user is waiting for the avatar (`interactive`).
    async fn sync_avatar(&mut self, slot: Slot, interactive: bool, may_upload: bool) {
        let image = self.avatar.as_ref().map(|a| a.hash);
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        let error = match conn.session.set_avatar(image).await {
            Ok(avatar_hash) => {
                debug!(server = %conn.session.server_name(), ?avatar_hash, "avatar set on the server");
                return;
            }
            Err(ClientError::ServerRejected { code, .. }) if code == "NOT_FOUND" && may_upload => {
                if let Some(avatar) = &self.avatar {
                    let blobs = conn.session.blob_transport();
                    let (host, port) = (conn.host.clone(), conn.port);
                    let (hash, png) = (avatar.hash, avatar.png.clone());
                    let tx = self.channels.avatar_tx.clone();
                    debug!(server = %conn.session.server_name(), %hash, "uploading our avatar");
                    tokio::spawn(async move {
                        let result = blobs
                            .upload(hash, png.len() as u64, Cursor::new(png), |_| {})
                            .await
                            .map(|_| ())
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(AvatarEvent::Uploaded {
                                host,
                                port,
                                hash,
                                interactive,
                                result,
                            })
                            .await;
                    });
                }
                return;
            }
            Err(e) => e.to_string(),
        };
        let server = conn.session.server_name().to_string();
        self.avatar_failed(&server, interactive, error).await;
    }

    /// Logs that our avatar could not be set on `server`, and tells the user if they are
    /// waiting for it.
    async fn avatar_failed(&self, server: &str, interactive: bool, error: String) {
        warn!(%server, %error, "failed to set our avatar on the server");
        if interactive {
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Could not set your avatar on {server}: {error}"
                )))
                .await;
        }
    }

    pub(super) async fn handle_avatar_event(&mut self, event: AvatarEvent) {
        match event {
            AvatarEvent::Made { request, result } => {
                if request != self.avatar_request {
                    debug!(request, "dropped an avatar picked before the latest one");
                    return;
                }
                match result {
                    Ok(avatar) => self.replace_avatar(Some(avatar)).await,
                    Err(e) => {
                        warn!(error = %e, "failed to make an avatar of the picked image");
                        self.update_tx
                            .emit(ClientUpdate::Error(format!(
                                "Could not use that image as your avatar: {e}"
                            )))
                            .await;
                    }
                }
            }
            AvatarEvent::Uploaded {
                host,
                port,
                hash,
                interactive,
                result,
            } => {
                // Our avatar changed meanwhile, and is being set separately.
                if self.avatar.as_ref().map(|a| a.hash) != Some(hash) {
                    return;
                }
                let slot = [Slot::Viewed, Slot::Background].into_iter().find(|&slot| {
                    self.servers
                        .get_mut(slot)
                        .is_some_and(|conn| conn.host == host && conn.port == port)
                });
                let Some(slot) = slot else {
                    return;
                };
                match result {
                    Ok(()) => self.sync_avatar(slot, interactive, false).await,
                    Err(error) => {
                        let server = self
                            .servers
                            .get_mut(slot)
                            .map(|conn| conn.session.server_name().to_string())
                            .unwrap_or(host);
                        self.avatar_failed(&server, interactive, error).await;
                    }
                }
            }
            AvatarEvent::ServerMade {
                request,
                host,
                port,
                result,
            } => {
                if request != self.server_avatar_request {
                    debug!(
                        request,
                        "dropped a server avatar picked before the latest one"
                    );
                    return;
                }
                let avatar = match result {
                    Ok(avatar) => avatar,
                    Err(e) => {
                        warn!(error = %e, "failed to make a server avatar of the picked image");
                        self.update_tx
                            .emit(ClientUpdate::Error(format!(
                                "Could not use that image as the server avatar: {e}"
                            )))
                            .await;
                        return;
                    }
                };
                let slot = [Slot::Viewed, Slot::Background].into_iter().find(|&slot| {
                    self.servers
                        .get_mut(slot)
                        .is_some_and(|conn| conn.host == host && conn.port == port)
                });
                if let Some(slot) = slot {
                    self.apply_server_avatar(slot, Some(avatar), request).await;
                }
            }
            AvatarEvent::ServerUploaded {
                request,
                host,
                port,
                hash,
                result,
            } => {
                if request != self.server_avatar_request {
                    debug!(
                        request,
                        "dropped a server avatar upload from before the latest one"
                    );
                    return;
                }
                let slot = [Slot::Viewed, Slot::Background].into_iter().find(|&slot| {
                    self.servers
                        .get_mut(slot)
                        .is_some_and(|conn| conn.host == host && conn.port == port)
                });
                let Some(slot) = slot else {
                    return;
                };
                match result {
                    Ok(()) => {
                        if let Some(conn) = self.servers.get_mut(slot)
                            && let Err(e) = conn.session.set_server_avatar(Some(hash)).await
                        {
                            warn!(
                                server = %conn.session.server_name(),
                                error = %e,
                                "failed to set server avatar after upload"
                            );
                            self.update_tx
                                .emit(ClientUpdate::Error(format!(
                                    "Could not set the server avatar: {e}"
                                )))
                                .await;
                        }
                    }
                    Err(error) => {
                        warn!(%host, port, %error, "failed to upload server avatar");
                        self.update_tx
                            .emit(ClientUpdate::Error(format!(
                                "Could not upload the server avatar: {error}"
                            )))
                            .await;
                    }
                }
            }
        }
    }
}
