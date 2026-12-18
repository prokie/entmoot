pub mod attachments;
pub mod avatars;
pub mod blob_gc;
mod blob_transfer;
pub mod blobs;
pub mod channels;
pub mod config;
pub mod db;
pub mod images;
pub mod presence;
pub mod session;
pub mod soundboard;
mod video_relay;
mod webp_encode;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use entmoot_net::tls::negotiated_alpn;
use entmoot_net::transport::bind_server_endpoint;
use entmoot_proto::ALPN_BULK_PROTOCOL;
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::InviteUri;
use entmoot_sfu::{EgressBudget, SfuRegistry};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::blob_gc::{SweepReport, spawn_blob_sweeper, sweep_unreferenced_blobs};
use crate::blobs::BlobStore;
use crate::channels::ChannelDirectory;
use crate::config::ServerConfig;
use crate::db::Database;
use crate::presence::OnlineRoster;
use crate::session::{ServerState, handle_bulk_connection, handle_connection};
use crate::soundboard::SoundboardDirectory;

pub struct RunningServer {
    local_addr: SocketAddr,
    fingerprint: CertFingerprint,
    bootstrap_invite_uri: Option<InviteUri>,
    db: Database,
    state: Arc<ServerState>,
    endpoint: quinn::Endpoint,
    shutdown_tx: watch::Sender<bool>,
    accept_task: JoinHandle<()>,
    active_speaker_task: JoinHandle<()>,
    blob_sweeper: JoinHandle<()>,
}

impl RunningServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn fingerprint(&self) -> CertFingerprint {
        self.fingerprint
    }

    pub fn bootstrap_invite_uri(&self) -> Option<&InviteUri> {
        self.bootstrap_invite_uri.as_ref()
    }

    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Deletes the blobs nothing uses that were last stored or claimed more than `grace` ago,
    /// as the server does by itself every [`blob_gc::SWEEP_INTERVAL`].
    pub async fn sweep_unreferenced_blobs(&self, grace: Duration) -> anyhow::Result<SweepReport> {
        sweep_unreferenced_blobs(&self.state.blobs, &self.state.db, grace).await
    }

    /// Closes every connection and stops accepting new ones.
    pub async fn shutdown(self) {
        info!("entmoot-server shutting down");
        let _ = self.shutdown_tx.send(true);
        self.endpoint.close(0u32.into(), b"server shutdown");
        let _ = self.accept_task.await;
        self.active_speaker_task.abort();
        self.blob_sweeper.abort();
    }
}

/// Initializes storage, TLS material, default channels, and starts accepting QUIC connections.
pub async fn start(config: ServerConfig) -> anyhow::Result<RunningServer> {
    let blobs = BlobStore::open(&config.blobs_dir(), config.blob_limits())?;

    let tls = config.load_tls()?;
    let fingerprint = tls.fingerprint;

    let db = Database::open(&config.db_path()).await?;
    let bootstrap_invite = db.ensure_defaults().await?;

    let endpoint = bind_server_endpoint(config.bind_addr, &tls)?;
    let local_addr = endpoint.local_addr()?;

    let bootstrap_invite_uri = bootstrap_invite
        .map(|inv| {
            InviteUri::try_new(
                config.public_host.clone(),
                local_addr.port(),
                Some(fingerprint),
                Some(inv.code),
            )
        })
        .transpose()?;

    info!(
        %local_addr,
        server_name = %config.server_name,
        fingerprint = %fingerprint.to_colon_hex(),
        max_egress_mbps = config.max_egress_mbps,
        "entmoot-server listening"
    );
    if let Some(uri) = &bootstrap_invite_uri {
        info!(invite_uri = %uri, "bootstrap owner invite ready");
    }
    if is_local_only_host(&config.public_host) {
        warn!(
            public_host = %config.public_host,
            "public_host is a loopback address, so invites only work on this machine; \
             set it to this server's public IP or domain"
        );
    }

    let (chat_tx, _) = broadcast::channel(512);
    let (server_avatar_tx, _) = watch::channel(db.server_avatar().await?.avatar_hash);
    let auth_timeout = Duration::from_millis(config.auth_timeout_ms.max(100));
    let egress = Arc::new(EgressBudget::new(config.max_egress_mbps));
    let sfu = SfuRegistry::with_egress_budget(Arc::clone(&egress));
    let active_speaker_task = sfu.spawn_active_speaker_task();
    let state = Arc::new(ServerState {
        server_name: config.server_name,
        fingerprint,
        db: db.clone(),
        channels: ChannelDirectory::new(db.clone()),
        soundboard: SoundboardDirectory::new(db.clone()),
        blobs,
        roster: OnlineRoster::default(),
        sfu,
        egress,
        chat_tx,
        server_avatar_tx,
        next_connection_id: AtomicU64::new(1),
        auth_timeout,
        public_host: config.public_host,
        public_port: local_addr.port(),
        pending_bulk: Mutex::new(HashMap::new()),
    });

    let blob_sweeper = spawn_blob_sweeper(Arc::clone(&state));

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let accept_endpoint = endpoint.clone();
    let accept_state = Arc::clone(&state);

    let accept_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    break;
                }
                incoming = accept_endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        break;
                    };
                    let state = Arc::clone(&accept_state);
                    tokio::spawn(async move {
                        match incoming.await {
                            Ok(conn) => {
                                if negotiated_alpn(&conn).as_deref() == Some(ALPN_BULK_PROTOCOL) {
                                    handle_bulk_connection(conn, state).await;
                                } else {
                                    handle_connection(conn, state).await;
                                }
                            }
                            Err(e) => warn!(error = %e, "QUIC handshake failed"),
                        }
                    });
                }
            }
        }
    });

    Ok(RunningServer {
        local_addr,
        fingerprint,
        bootstrap_invite_uri,
        db,
        state,
        endpoint,
        shutdown_tx,
        accept_task,
        active_speaker_task,
        blob_sweeper,
    })
}

/// Whether `host` only reaches this machine, which makes invites useless to anyone else.
fn is_local_only_host(host: &str) -> bool {
    match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(ip) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

#[cfg(test)]
mod tests {
    use super::is_local_only_host;

    #[test]
    fn recognizes_local_only_hosts() {
        for host in [
            "127.0.0.1",
            "::1",
            "[::1]",
            "0.0.0.0",
            "localhost",
            "LocalHost",
        ] {
            assert!(is_local_only_host(host), "{host}");
        }
        for host in [
            "203.0.113.7",
            "2001:db8::1",
            "chat.example.com",
            "192.168.1.20",
        ] {
            assert!(!is_local_only_host(host), "{host}");
        }
    }
}
