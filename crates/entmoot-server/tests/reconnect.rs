//! The client actor reconnects by itself when its server goes away and comes back.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use entmoot_client_core::{ClientCommand, ClientProfileStore, ClientUpdate, run_client_actor};
use entmoot_server::RunningServer;
use entmoot_server::config::ServerConfig;
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Starts a server keeping its data in `data_dir`, on `port` (`0` picks one). A port the
/// previous server on it still holds is retried for a while.
async fn start_server(data_dir: &Path, port: u16) -> RunningServer {
    let config = || ServerConfig {
        server_name: "Restarting".to_string(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        public_host: "127.0.0.1".to_string(),
        data_dir: data_dir.to_path_buf(),
        ..ServerConfig::default()
    };
    for _ in 0..50 {
        match entmoot_server::start(config()).await {
            Ok(server) => return server,
            Err(e) => {
                eprintln!("server did not start yet: {e:#}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    panic!("server did not start on port {port}");
}

/// A client actor with a fresh profile in `dir`.
fn start_client(
    dir: &Path,
) -> (
    mpsc::UnboundedSender<ClientCommand>,
    mpsc::Receiver<ClientUpdate>,
) {
    let store = ClientProfileStore::open_at(dir.join("config"), dir.join("data"));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (update_tx, update_rx) = mpsc::channel(256);
    tokio::spawn(run_client_actor(store, cmd_rx, update_tx));
    (cmd_tx, update_rx)
}

/// Skips updates until `pick` returns something.
async fn wait_for<T>(
    updates: &mut mpsc::Receiver<ClientUpdate>,
    mut pick: impl FnMut(ClientUpdate) -> Option<T>,
) -> T {
    timeout(Duration::from_secs(30), async {
        loop {
            let update = updates.recv().await.expect("client actor stopped");
            if let Some(found) = pick(update) {
                return found;
            }
        }
    })
    .await
    .expect("timed out waiting for a client update")
}

/// Connects with the server's bootstrap invite and returns our user ID.
async fn connect(
    server: &RunningServer,
    commands: &mpsc::UnboundedSender<ClientCommand>,
    updates: &mut mpsc::Receiver<ClientUpdate>,
) -> String {
    commands
        .send(ClientCommand::Connect {
            uri: server.bootstrap_invite_uri().unwrap().clone(),
            display_name: "Alice".into(),
        })
        .unwrap();
    wait_for(updates, |u| match u {
        ClientUpdate::Connected { self_user, .. } => Some(self_user.id),
        ClientUpdate::Error(e) => panic!("{e}"),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn the_client_reconnects_when_its_server_restarts() {
    let server_dir = tempdir().unwrap();
    let client_dir = tempdir().unwrap();
    let server = start_server(server_dir.path(), 0).await;
    let port = server.local_addr().port();
    let (commands, mut updates) = start_client(client_dir.path());
    let user_id = connect(&server, &commands, &mut updates).await;

    server.shutdown().await;
    let lost_port = wait_for(&mut updates, |u| match u {
        ClientUpdate::ConnectionLost { port, .. } => Some(port),
        ClientUpdate::Disconnected { reason } => panic!("disconnected: {reason:?}"),
        _ => None,
    })
    .await;
    assert_eq!(lost_port, port);
    wait_for(&mut updates, |u| {
        matches!(u, ClientUpdate::Reconnecting { attempt: 1, .. }).then_some(())
    })
    .await;

    // Back on the same port, with the same certificate and members.
    let _server = start_server(server_dir.path(), port).await;
    let reconnected_id = wait_for(&mut updates, |u| match u {
        ClientUpdate::Connected { self_user, .. } => Some(self_user.id),
        ClientUpdate::Disconnected { reason } => panic!("gave up: {reason:?}"),
        _ => None,
    })
    .await;
    assert_eq!(reconnected_id, user_id);
}

#[tokio::test]
async fn the_client_stops_reconnecting_when_the_certificate_changes() {
    let server_dir = tempdir().unwrap();
    let client_dir = tempdir().unwrap();
    let server = start_server(server_dir.path(), 0).await;
    let port = server.local_addr().port();
    let (commands, mut updates) = start_client(client_dir.path());
    connect(&server, &commands, &mut updates).await;

    server.shutdown().await;
    wait_for(&mut updates, |u| {
        matches!(u, ClientUpdate::ConnectionLost { .. }).then_some(())
    })
    .await;

    // Another server, with another certificate, on the pinned address.
    let other_dir = tempdir().unwrap();
    let _other = start_server(other_dir.path(), port).await;
    let reason = wait_for(&mut updates, |u| match u {
        ClientUpdate::Disconnected { reason } => Some(reason),
        ClientUpdate::Connected { .. } => panic!("connected to a server with another certificate"),
        _ => None,
    })
    .await;
    let reason = reason.expect("a reason for giving up");
    assert!(reason.contains("Restarting"), "{reason}");
}
