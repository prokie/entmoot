//! Unit and UI-integration tests for [`crate::EntmootApp`].

mod chat;
mod media;
mod moderation;
pub(crate) mod search;
mod servers;
mod tray;

use entmoot_client_core::{ClientCommand, ClientUpdate, SavedServer, VideoFrameSlot};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::CertFingerprint;
use entmoot_proto::wire::{ChannelInfo, ChannelKind, Role, UserInfo, VoiceParticipant};
use tokio::sync::mpsc;

use crate::{EntmootApp, Message};

pub(crate) fn connected_app() -> EntmootApp {
    let (mut app, _) = EntmootApp::boot();
    let _ = app.update(core_update(ClientUpdate::Connected {
        server_name: "Test".into(),
        server_avatar_hash: None,
        host: "127.0.0.1".into(),
        port: 4433,
        server_fingerprint: CertFingerprint::from_bytes([0; 32]),
        self_user: UserInfo::default(),
        channels: Vec::new(),
        users: Vec::new(),
        read_states: Vec::new(),
        voice_channels: Vec::new(),
        soundboard_sounds: Vec::new(),
        saved_servers: Vec::new(),
    }));
    app
}

fn core_update(update: ClientUpdate) -> Message {
    Message::CoreUpdate(Box::new(update))
}

pub(crate) fn watching(track_id: u32) -> Message {
    core_update(ClientUpdate::VideoStreamWatching {
        track_id,
        frame_slot: VideoFrameSlot::default(),
    })
}

/// Connected to a server at `host` with a text and a voice channel.
fn connected_to(host: &str) -> Message {
    let channel = |id: &str, kind: ChannelKind| ChannelInfo {
        id: id.into(),
        name: id.into(),
        kind: kind as i32,
        ..ChannelInfo::default()
    };
    core_update(ClientUpdate::Connected {
        server_name: format!("Server {host}"),
        server_avatar_hash: None,
        host: host.into(),
        port: 4433,
        server_fingerprint: CertFingerprint::from_bytes([0; 32]),
        self_user: UserInfo::default(),
        channels: vec![
            channel("general", ChannelKind::ChannelText),
            channel("lounge", ChannelKind::ChannelVoice),
        ],
        users: Vec::new(),
        read_states: Vec::new(),
        voice_channels: Vec::new(),
        soundboard_sounds: Vec::new(),
        saved_servers: ["10.0.0.1", "10.0.0.2"]
            .map(|host| SavedServer {
                name: host.into(),
                host: host.into(),
                port: 4433,
                fingerprint: None,
                avatar_hash: None,
            })
            .to_vec(),
    })
}

fn joined_lounge() -> Message {
    core_update(ClientUpdate::VoiceJoined {
        channel_id: "lounge".into(),
        assigned_track_id: 1,
        participants: Vec::new(),
        active_streams: Vec::new(),
        active_speakers: Vec::new(),
        bitrate_kbps: 64,
    })
}

fn loads(sent: &[ClientCommand]) -> Vec<&str> {
    sent.iter()
        .filter_map(|cmd| match cmd {
            ClientCommand::LoadMessages { channel_id, .. } => Some(channel_id.as_str()),
            _ => None,
        })
        .collect()
}

/// A voice channel `lounge` holding us and `others`, with each of them a member of `role`.
fn in_voice_with(app: &mut EntmootApp, self_role: Role, others: &[(&str, Role)]) {
    let conn = app.connected.as_mut().unwrap();
    conn.self_user = UserInfo {
        id: "me".into(),
        display_name: "Me".into(),
        role: self_role as i32,
        online: true,
        ..UserInfo::default()
    };
    conn.users = std::iter::once(conn.self_user.clone())
        .chain(others.iter().map(|(id, role)| UserInfo {
            id: (*id).into(),
            display_name: id.to_uppercase(),
            role: *role as i32,
            online: true,
            public_key: (0..32).collect(),
            ..UserInfo::default()
        }))
        .collect();
    conn.channels = vec![ChannelInfo {
        id: "lounge".into(),
        name: "Lounge".into(),
        kind: ChannelKind::ChannelVoice as i32,
        ..ChannelInfo::default()
    }];
    conn.active_voice_channel = Some("lounge".into());
    conn.voice_participants = conn
        .users
        .iter()
        .zip(1..)
        .map(|(u, track)| VoiceParticipant {
            user_id: u.id.clone(),
            display_name: u.display_name.clone(),
            voice_track_id: track,
            ..VoiceParticipant::default()
        })
        .collect();
}

fn sent_commands(rx: &mut mpsc::UnboundedReceiver<ClientCommand>) -> Vec<ClientCommand> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn blob(n: u8) -> BlobHash {
    BlobHash::from_bytes([n; 32])
}

/// Where each text input sits in the main window's widget tree: the child indexes leading
/// to it, with each node's state tag. Widget state, focus included, survives a new view
/// only where this path stays the same.
fn text_input_paths(app: &EntmootApp) -> Vec<Vec<(usize, iced::advanced::widget::tree::Tag)>> {
    use iced::advanced::widget::Tree;

    fn walk(
        tree: &Tree,
        input: iced::advanced::widget::tree::Tag,
        path: &mut Vec<(usize, iced::advanced::widget::tree::Tag)>,
        found: &mut Vec<Vec<(usize, iced::advanced::widget::tree::Tag)>>,
    ) {
        if tree.tag == input {
            found.push(path.clone());
        }
        for (index, child) in tree.children.iter().enumerate() {
            path.push((index, child.tag));
            walk(child, input, path, found);
            path.pop();
        }
    }

    let probe: iced::Element<'_, Message> = iced::widget::text_input("", "").into();
    let input = Tree::new(&probe).tag;
    let view = app.view(app.main_window);
    let mut found = Vec::new();
    walk(&Tree::new(&view), input, &mut Vec::new(), &mut found);
    found
}
