//! The client actor reconnects by itself when its server goes away and comes back, and stops
//! connecting to a server that does not answer when asked.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use entmoot_client_core::{
    ClientCommand, ClientProfileStore, ClientUpdate, MessagePage, run_client_actor,
};
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{ChatMessage, chat_event};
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
        ClientUpdate::ConnectFailed { reason, .. } => panic!("{reason}"),
        ClientUpdate::Error(e) => panic!("{e}"),
        _ => None,
    })
    .await
}

/// Searches for `query` and returns the messages found, or why that failed.
async fn search(
    query: &str,
    commands: &mpsc::UnboundedSender<ClientCommand>,
    updates: &mut mpsc::Receiver<ClientUpdate>,
) -> Result<Vec<ChatMessage>, String> {
    commands
        .send(ClientCommand::SearchMessages {
            query: query.into(),
            before_message_id: None,
            limit: 10,
        })
        .unwrap();
    wait_for(updates, |u| match u {
        ClientUpdate::MessageSearchFinished { result, .. } => Some(result),
        _ => None,
    })
    .await
    .map(|found| found.messages)
}

#[tokio::test]
async fn the_client_reconnects_when_its_server_restarts() {
    let server_dir = tempdir().unwrap();
    let client_dir = tempdir().unwrap();
    let server = start_server(server_dir.path(), 0).await;
    let port = server.local_addr().port();
    let (commands, mut updates) = start_client(client_dir.path());
    let user_id = connect(&server, &commands, &mut updates).await;
    let general = server.db().list_channels().await.unwrap().remove(0).id;
    commands
        .send(ClientCommand::SendMessage {
            channel_id: general.clone(),
            content: "sent before the restart".into(),
            reply_to_id: None,
            attachments: Vec::new(),
        })
        .unwrap();
    let sent = wait_for(&mut updates, |u| match u {
        ClientUpdate::ChatEvent(event) => match event.event {
            Some(chat_event::Event::MessageCreated(message)) => Some(message),
            _ => None,
        },
        _ => None,
    })
    .await;

    server.shutdown().await;
    let lost_port = wait_for(&mut updates, |u| match u {
        ClientUpdate::ConnectionLost { port, .. } => Some(port),
        ClientUpdate::Disconnected => panic!("disconnected"),
        _ => None,
    })
    .await;
    assert_eq!(lost_port, port);
    wait_for(&mut updates, |u| {
        matches!(u, ClientUpdate::Reconnecting { attempt: 1, .. }).then_some(())
    })
    .await;

    // Nothing can be searched meanwhile, and the search says so.
    search("restart", &commands, &mut updates)
        .await
        .expect_err("the server is away");

    // Back on the same port, with the same certificate, members and messages.
    let _server = start_server(server_dir.path(), port).await;
    let reconnected_id = wait_for(&mut updates, |u| match u {
        ClientUpdate::Connected { self_user, .. } => Some(self_user.id),
        ClientUpdate::ConnectFailed { reason, .. } => panic!("gave up: {reason}"),
        _ => None,
    })
    .await;
    assert_eq!(reconnected_id, user_id);
    let found = search("restart", &commands, &mut updates).await.unwrap();
    assert_eq!(found, std::slice::from_ref(&sent));
    let page = MessagePage::Around(sent.id.clone());
    commands
        .send(ClientCommand::LoadMessages {
            channel_id: general,
            page: page.clone(),
            limit: 10,
        })
        .unwrap();
    let (loaded_page, history) = wait_for(&mut updates, |u| match u {
        ClientUpdate::MessagesLoaded { page, result, .. } => Some((page, result.unwrap())),
        _ => None,
    })
    .await;
    assert_eq!(loaded_page, page);
    assert_eq!(history.messages, [sent]);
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
    let (failed_port, reason) = wait_for(&mut updates, |u| match u {
        ClientUpdate::ConnectFailed { port, reason, .. } => Some((port, reason)),
        ClientUpdate::Connected { .. } => panic!("connected to a server with another certificate"),
        _ => None,
    })
    .await;
    assert_eq!(failed_port, port);
    assert_eq!(reason, "Certificate rejected");
    wait_for(&mut updates, |u| {
        matches!(u, ClientUpdate::Disconnected).then_some(())
    })
    .await;
}

/// The port of the server we stop connecting to next, which must happen at once: well before a
/// connect would time out.
async fn next_cancelled_port(updates: &mut mpsc::Receiver<ClientUpdate>) -> u16 {
    let cancelled = wait_for(updates, |u| match u {
        ClientUpdate::ConnectCancelled { port, .. } => Some(port),
        ClientUpdate::ConnectFailed { reason, .. } => panic!("failed: {reason}"),
        _ => None,
    });
    timeout(Duration::from_secs(2), cancelled)
        .await
        .expect("connecting was not stopped at once")
}

#[tokio::test]
async fn connecting_to_a_silent_server_can_be_cancelled_or_replaced() {
    // Holds two ports that take packets but never answer, like a stopped server's.
    let silent = [(); 2].map(|()| std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let ports = silent.each_ref().map(|s| s.local_addr().unwrap().port());
    let client_dir = tempdir().unwrap();
    let (commands, mut updates) = start_client(client_dir.path());
    let connect = |port| ClientCommand::Connect {
        uri: InviteUri::try_new("127.0.0.1", port, None, None).unwrap(),
        display_name: "Alice".into(),
    };

    // A second connect stops the first.
    commands.send(connect(ports[0])).unwrap();
    commands.send(connect(ports[1])).unwrap();
    assert_eq!(next_cancelled_port(&mut updates).await, ports[0]);

    // Cancelling does not wait for the server to time out.
    commands
        .send(ClientCommand::CancelConnect {
            host: "127.0.0.1".into(),
            port: ports[1],
        })
        .unwrap();
    assert_eq!(next_cancelled_port(&mut updates).await, ports[1]);
}
