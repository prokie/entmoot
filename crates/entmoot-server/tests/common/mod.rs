//! Shared setup for the integration tests: a server on a free local port with its own data
//! directory, and clients connected to it.

// Each test binary uses only some of these.
#![allow(dead_code)]

use std::fmt::Debug;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::Deref;
use std::path::Path;

use entmoot_client_core::{BlobTransport, ClientError, ClientIdentity, ClientSession};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ChannelInfo, ChannelKind, ClientCapabilities, Role};
use entmoot_server::RunningServer;
use entmoot_server::config::ServerConfig;
use tempfile::TempDir;

/// A running server and the temporary directory its data is in. Dereferences to the server.
pub struct TestServer {
    server: RunningServer,
    config: ServerConfig,
    /// Dropped after `server`, which it outlives.
    dir: TempDir,
}

impl TestServer {
    /// Starts a server named `name` on a free local port.
    pub async fn start(name: &str) -> Self {
        Self::start_with(name, |_| {}).await
    }

    /// Starts a server named `name` on a free local port, with its config changed by
    /// `configure`.
    pub async fn start_with(name: &str, configure: impl FnOnce(&mut ServerConfig)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ServerConfig {
            server_name: name.to_string(),
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            public_host: "127.0.0.1".to_string(),
            data_dir: dir.path().join("server"),
            ..ServerConfig::default()
        };
        configure(&mut config);
        let server = entmoot_server::start(config.clone()).await.unwrap();
        Self {
            server,
            config,
            dir,
        }
    }

    /// The config the server was started with.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// A directory for the test's own files, deleted along with the server's data.
    pub fn scratch_dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn port(&self) -> u16 {
        self.server.local_addr().port()
    }

    /// The bootstrap invite: whoever redeems it first becomes the owner.
    pub fn owner_uri(&self) -> InviteUri {
        self.server.bootstrap_invite_uri().unwrap().clone()
    }

    /// The server's address, pinned to its certificate: with `invite_code` for joining, or
    /// without one for members who already joined.
    pub fn uri(&self, invite_code: Option<String>) -> InviteUri {
        InviteUri::try_new(
            "127.0.0.1",
            self.port(),
            Some(self.server.fingerprint()),
            invite_code,
        )
        .unwrap()
    }

    /// An invite to join as a member, created by `inviter` and usable `uses` times within an
    /// hour.
    pub async fn invite(&self, inviter: &mut ClientSession, uses: u32) -> InviteUri {
        let invite = inviter
            .create_invite(Role::Member, uses, 3600)
            .await
            .unwrap();
        self.uri(Some(invite.code))
    }

    /// Connects `identity` as `name` at `uri`, with default capabilities.
    pub async fn connect(
        &self,
        uri: &InviteUri,
        identity: &ClientIdentity,
        name: &str,
    ) -> ClientSession {
        ClientSession::connect(uri, identity, name, ClientCapabilities::default())
            .await
            .unwrap()
    }

    /// Connects a new identity as `name` with the bootstrap invite, which makes it the owner.
    pub async fn connect_owner(&self, name: &str) -> ClientSession {
        self.connect(&self.owner_uri(), &ClientIdentity::generate(), name)
            .await
    }

    /// Connects a new identity as `name`, invited as a member by `inviter`.
    pub async fn connect_member(&self, inviter: &mut ClientSession, name: &str) -> ClientSession {
        let uri = self.invite(inviter, 1).await;
        self.connect(&uri, &ClientIdentity::generate(), name).await
    }

    pub async fn shutdown(self) {
        self.server.shutdown().await;
    }
}

impl Deref for TestServer {
    type Target = RunningServer;

    fn deref(&self) -> &RunningServer {
        &self.server
    }
}

/// The first channel of `kind` in `channels`.
pub fn first_channel(channels: &[ChannelInfo], kind: ChannelKind) -> ChannelInfo {
    channels
        .iter()
        .find(|c| c.kind == kind as i32)
        .unwrap_or_else(|| panic!("no {kind:?} channel"))
        .clone()
}

/// The code the server refused a request with. Panics if it did not refuse it.
pub fn rejection_code(result: Result<impl Debug, ClientError>) -> String {
    match result {
        Err(ClientError::ServerRejected { code, .. }) => code,
        other => panic!("expected a server rejection, got {other:?}"),
    }
}

/// Whether the server still stores blob `hash`.
pub async fn is_stored(blobs: &BlobTransport, hash: BlobHash) -> bool {
    match blobs.download(hash, &mut Vec::new(), |_| {}).await {
        Ok(_) => true,
        Err(ClientError::ServerRejected { code, .. }) if code == "NOT_FOUND" => false,
        Err(e) => panic!("download failed: {e:?}"),
    }
}
