//! Unit tests for [`SfuRegistry`] voice fanout, moderation, active speakers, video GOPs, and
//! egress budgets.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use entmoot_proto::media::{
    AudioCodecId, AudioFlags, AudioPacketHeader, VideoCodecId, VideoFrameFlags, VideoFrameHeader,
    VideoGopFlags, VideoGopHeader,
};
use entmoot_proto::wire::{
    ClientCapabilities, VideoCodec, VideoStreamKind, VoiceChannelParticipants, VoiceKicked,
    VoiceMoved, VoiceRoomEvent, voice_room_event,
};
use tokio::sync::{broadcast, mpsc};

use crate::room::SPEAKER_HOLD;
use crate::video::PLI_MIN_INTERVAL;
use crate::{
    DatagramSendError, DatagramSink, EgressBudget, ForwardStats, JoinVoicePeer, SfuError,
    SfuRegistry, StartVideoStreamParams, ViewerVideoMessage,
};

#[derive(Default)]
struct MockSink {
    received: Mutex<Vec<Bytes>>,
}

impl MockSink {
    fn take_all(&self) -> Vec<Bytes> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

impl DatagramSink for MockSink {
    fn send_datagram(&self, payload: Bytes) -> Result<(), DatagramSendError> {
        self.received.lock().unwrap().push(payload);
        Ok(())
    }
}

fn build_audio_packet(track_id: u32, flags: AudioFlags, seq: u32, body: &[u8]) -> Bytes {
    let hdr = AudioPacketHeader {
        flags,
        codec: AudioCodecId::Opus,
        track_id,
        seq,
        timestamp_us: 20_000 * u64::from(seq),
    };
    let mut buf = BytesMut::with_capacity(AudioPacketHeader::ENCODED_LEN + body.len());
    hdr.encode(&mut buf);
    buf.extend_from_slice(body);
    buf.freeze()
}

fn encode_gop_header(header: VideoGopHeader) -> Bytes {
    let mut buf = BytesMut::with_capacity(VideoGopHeader::ENCODED_LEN);
    header.encode(&mut buf);
    buf.freeze()
}

fn encode_frame_header(header: VideoFrameHeader) -> Bytes {
    let mut buf = BytesMut::with_capacity(VideoFrameHeader::ENCODED_LEN);
    header.encode(&mut buf);
    buf.freeze()
}

#[tokio::test]
async fn zero_copy_fanout_respects_mute_deafen_and_track_validation() {
    let sfu = SfuRegistry::new();

    let alice_sink = Arc::new(MockSink::default());
    let bob_sink = Arc::new(MockSink::default());
    let carol_sink = Arc::new(MockSink::default());

    let (alice_tx, mut alice_ev) = mpsc::channel(16);
    let (bob_tx, _bob_ev) = mpsc::channel(16);
    let (carol_tx, _carol_ev) = mpsc::channel(16);
    let (alice_vtx, _alice_vrx) = mpsc::channel(16);
    let (bob_vtx, _bob_vrx) = mpsc::channel(16);
    let (carol_vtx, _carol_vrx) = mpsc::channel(16);

    let alice = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 1,
                user_id: "u1".into(),
                display_name: "Alice".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: alice_sink.clone(),
                events_tx: alice_tx,
                video_tx: alice_vtx,
            },
        )
        .await;

    let bob = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 2,
                user_id: "u2".into(),
                display_name: "Bob".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: bob_sink.clone(),
                events_tx: bob_tx,
                video_tx: bob_vtx,
            },
        )
        .await;

    let _carol = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 3,
                user_id: "u3".into(),
                display_name: "Carol".into(),
                self_muted: false,
                self_deafened: true,
                capabilities: None,
                sink: carol_sink.clone(),
                events_tx: carol_tx,
                video_tx: carol_vtx,
            },
        )
        .await;

    let ev1 = alice_ev.recv().await.unwrap();
    assert!(matches!(ev1.event, Some(voice_room_event::Event::Joined(p)) if p.user_id == "u2"));
    let ev2 = alice_ev.recv().await.unwrap();
    assert!(matches!(ev2.event, Some(voice_room_event::Event::Joined(p)) if p.user_id == "u3"));

    let pkt = build_audio_packet(
        alice.assigned_voice_track_id,
        AudioFlags::STEREO,
        1,
        b"opus-frame",
    );
    let stats = sfu.forward_audio_datagram("u1", 1, pkt.clone()).await;
    assert_eq!(
        stats,
        ForwardStats {
            delivered: 1,
            dropped: 0,
            rejected: false
        }
    );
    assert!(alice_sink.take_all().is_empty());
    assert_eq!(bob_sink.take_all(), vec![pkt]);
    assert!(carol_sink.take_all().is_empty());

    let spoofed = build_audio_packet(bob.assigned_voice_track_id, AudioFlags::STEREO, 2, b"spoof");
    let stats = sfu.forward_audio_datagram("u1", 1, spoofed).await;
    assert!(stats.rejected);
    assert!(bob_sink.take_all().is_empty());

    sfu.set_voice_state("u1", 1, true, false).await.unwrap();
    let muted_pkt = build_audio_packet(
        alice.assigned_voice_track_id,
        AudioFlags::STEREO,
        3,
        b"muted",
    );
    assert!(
        sfu.forward_audio_datagram("u1", 1, muted_pkt)
            .await
            .rejected
    );

    sfu.leave_voice("u1", 1).await;
    sfu.leave_voice("u2", 2).await;
    sfu.leave_voice("u3", 3).await;
    assert_eq!(sfu.room_count().await, 0);
}

fn join_peer(
    user_id: &str,
    connection_id: u64,
) -> (
    JoinVoicePeer,
    mpsc::Receiver<VoiceRoomEvent>,
    mpsc::Receiver<ViewerVideoMessage>,
) {
    let (events_tx, events_rx) = mpsc::channel(64);
    let (video_tx, video_rx) = mpsc::channel(16);
    let peer = JoinVoicePeer {
        connection_id,
        user_id: user_id.into(),
        display_name: user_id.into(),
        self_muted: false,
        self_deafened: false,
        capabilities: None,
        sink: Arc::new(MockSink::default()),
        events_tx,
        video_tx,
    };
    (peer, events_rx, video_rx)
}

/// Drains queued events and returns the viewer lists sent for `track`, in order.
fn viewer_events(rx: &mut mpsc::Receiver<VoiceRoomEvent>, track: u32) -> Vec<Vec<String>> {
    let mut lists = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Some(voice_room_event::Event::StreamViewers(v)) = ev.event
            && v.video_track_id == track
        {
            lists.push(v.user_ids);
        }
    }
    lists
}

/// The next queued event that is not a viewer list.
fn next_non_viewer_event(rx: &mut mpsc::Receiver<VoiceRoomEvent>) -> Option<VoiceRoomEvent> {
    loop {
        let ev = rx.try_recv().ok()?;
        if !matches!(ev.event, Some(voice_room_event::Event::StreamViewers(_))) {
            return Some(ev);
        }
    }
}

/// Drains queued events and returns the speaker sets of the `ActiveSpeakers` ones, in order.
fn speaker_events(rx: &mut mpsc::Receiver<VoiceRoomEvent>) -> Vec<Vec<String>> {
    let mut sets = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Some(voice_room_event::Event::ActiveSpeakers(s)) = ev.event {
            sets.push(s.user_ids);
        }
    }
    sets
}

#[tokio::test]
async fn active_speakers_follow_speech_flags_hold_mute_and_leave() {
    let sfu = SfuRegistry::new();
    let (alice_peer, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob_peer, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
    let alice = sfu.join_voice("lounge", alice_peer).await;
    let bob = sfu.join_voice("lounge", bob_peer).await;
    assert!(bob.active_speaker_user_ids.is_empty());

    // Frames without the speech flag (e.g. Open Mic background noise) are not speech.
    let quiet = build_audio_packet(
        alice.assigned_voice_track_id,
        AudioFlags::EMPTY,
        1,
        b"noise",
    );
    assert!(!sfu.forward_audio_datagram("alice", 1, quiet).await.rejected);
    sfu.sweep_active_speakers().await;
    assert!(speaker_events(&mut bob_ev).is_empty());

    let speech = |seq| {
        build_audio_packet(
            alice.assigned_voice_track_id,
            AudioFlags::SPEECH,
            seq,
            b"speech",
        )
    };
    assert!(
        !sfu.forward_audio_datagram("alice", 1, speech(2))
            .await
            .rejected
    );
    sfu.sweep_active_speakers().await;
    assert_eq!(speaker_events(&mut bob_ev), vec![vec!["alice".to_string()]]);
    assert_eq!(
        speaker_events(&mut alice_ev),
        vec![vec!["alice".to_string()]]
    );

    // An unchanged set is not re-sent, and late joiners get it in their join snapshot.
    sfu.sweep_active_speakers().await;
    assert!(speaker_events(&mut bob_ev).is_empty());
    let (carol_peer, mut carol_ev, _carol_vrx) = join_peer("carol", 3);
    let carol = sfu.join_voice("lounge", carol_peer).await;
    assert_eq!(carol.active_speaker_user_ids, vec!["alice".to_string()]);

    // The speaker is dropped once the hold time passes without speech.
    let later = sfu.now_ms() + SPEAKER_HOLD.as_millis() as u64 + 1;
    sfu.sweep_active_speakers_at(later).await;
    assert_eq!(speaker_events(&mut bob_ev), vec![Vec::<String>::new()]);
    assert_eq!(speaker_events(&mut carol_ev), vec![Vec::<String>::new()]);

    // Muting ends speaking immediately, without waiting for the hold time.
    assert!(
        !sfu.forward_audio_datagram("alice", 1, speech(3))
            .await
            .rejected
    );
    sfu.sweep_active_speakers().await;
    assert_eq!(speaker_events(&mut bob_ev), vec![vec!["alice".to_string()]]);
    sfu.set_voice_state("alice", 1, true, false).await.unwrap();
    sfu.sweep_active_speakers().await;
    assert_eq!(speaker_events(&mut bob_ev), vec![Vec::<String>::new()]);

    // Leaving while speaking sends the shrunken set right away.
    sfu.set_voice_state("alice", 1, false, false).await.unwrap();
    assert!(
        !sfu.forward_audio_datagram("alice", 1, speech(4))
            .await
            .rejected
    );
    sfu.sweep_active_speakers().await;
    assert_eq!(speaker_events(&mut bob_ev), vec![vec!["alice".to_string()]]);
    sfu.leave_voice("alice", 1).await;
    assert_eq!(speaker_events(&mut bob_ev), vec![Vec::<String>::new()]);
    assert_eq!(speaker_events(&mut carol_ev).last(), Some(&Vec::new()));
}

/// Drains queued voice channel updates as `(channel_id, [(user_id, muted)])`.
fn channel_updates(
    rx: &mut broadcast::Receiver<VoiceChannelParticipants>,
) -> Vec<(String, Vec<(String, bool)>)> {
    let mut updates = Vec::new();
    while let Ok(update) = rx.try_recv() {
        let people = update
            .participants
            .into_iter()
            .map(|p| (p.user_id, p.self_muted))
            .collect();
        updates.push((update.channel_id, people));
    }
    updates
}

#[tokio::test]
async fn voice_channel_participants_are_published_to_subscribers() {
    let sfu = SfuRegistry::new();
    let (mut rx, snapshot) = sfu.subscribe_voice_channels().await;
    assert!(snapshot.is_empty());

    let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    sfu.join_voice("lounge", alice_peer).await;
    let alice = || ("alice".to_string(), false);
    assert_eq!(
        channel_updates(&mut rx),
        vec![("lounge".to_string(), vec![alice()])]
    );

    // A late subscriber starts from a snapshot instead of the history.
    let (bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
    sfu.join_voice("lobby", bob_peer).await;
    let (mut late_rx, snapshot) = sfu.subscribe_voice_channels().await;
    let snapshot: Vec<(String, usize)> = snapshot
        .into_iter()
        .map(|c| (c.channel_id, c.participants.len()))
        .collect();
    assert_eq!(
        snapshot,
        vec![("lobby".to_string(), 1), ("lounge".to_string(), 1)]
    );
    assert!(channel_updates(&mut late_rx).is_empty());

    sfu.set_voice_state("alice", 1, true, false).await.unwrap();
    let alice_muted = ("alice".to_string(), true);
    let bob = ("bob".to_string(), false);
    assert_eq!(
        channel_updates(&mut late_rx),
        vec![("lounge".to_string(), vec![alice_muted])]
    );

    // Switching channels updates both; leaving empties the channel.
    let (alice_peer, _alice_ev2, _alice_vrx2) = join_peer("alice", 1);
    sfu.join_voice("lobby", alice_peer).await;
    assert_eq!(
        channel_updates(&mut late_rx),
        vec![
            ("lounge".to_string(), vec![]),
            ("lobby".to_string(), vec![alice(), bob.clone()]),
        ]
    );
    sfu.leave_voice("alice", 1).await;
    sfu.leave_voice("bob", 2).await;
    assert_eq!(
        channel_updates(&mut late_rx),
        vec![
            ("lobby".to_string(), vec![bob]),
            ("lobby".to_string(), vec![]),
        ]
    );
    assert_eq!(channel_updates(&mut rx).len(), 6);
}

#[tokio::test]
async fn voice_channel_participants_track_screen_sharing() {
    let sfu = SfuRegistry::new();
    let (mut rx, _) = sfu.subscribe_voice_channels().await;

    let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    sfu.join_voice("lounge", alice_peer).await;
    let initial = rx.try_recv().unwrap();
    assert!(!initial.participants[0].screen_sharing);

    // Starting a webcam does not set `screen_sharing` or emit a participant broadcast.
    let cam = StartVideoStreamParams {
        kind: VideoStreamKind::VideoStreamWebcam,
        ..screen_params()
    };
    sfu.start_video_stream("alice", 1, cam).await.unwrap();
    assert!(rx.try_recv().is_err());

    // Starting a screen share flips `screen_sharing` to true in broadcasts and snapshots.
    let screen = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap();
    let started = rx.try_recv().unwrap();
    assert!(started.participants[0].screen_sharing);

    let (_late_rx, snapshot) = sfu.subscribe_voice_channels().await;
    assert!(snapshot[0].participants[0].screen_sharing);

    // Stopping the screen share flips `screen_sharing` back to false.
    sfu.stop_video_stream("alice", 1, screen.video_track_id)
        .await
        .unwrap();
    let stopped = rx.try_recv().unwrap();
    assert!(!stopped.participants[0].screen_sharing);

    // Leaving voice while sharing clears the channel cleanly.
    sfu.start_video_stream("alice", 1, screen_params())
        .await
        .unwrap();
    assert!(rx.try_recv().unwrap().participants[0].screen_sharing);
    sfu.leave_voice("alice", 1).await;
    assert!(rx.try_recv().unwrap().participants.is_empty());
}

#[tokio::test]
async fn renames_reach_the_room_and_later_joiners() {
    let sfu = SfuRegistry::new();
    let (alice, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
    sfu.join_voice("lounge", alice).await;
    sfu.join_voice("lounge", bob).await;
    sfu.start_video_stream("alice", 1, screen_params())
        .await
        .unwrap();
    while alice_ev.try_recv().is_ok() {}
    while bob_ev.try_recv().is_ok() {}
    let (mut channels_rx, _) = sfu.subscribe_voice_channels().await;

    sfu.rename_peer("alice", "Alicia").await;
    for rx in [&mut alice_ev, &mut bob_ev] {
        let Some(voice_room_event::Event::StateUpdated(p)) = rx.try_recv().unwrap().event else {
            panic!("expected a state update");
        };
        assert_eq!(
            (p.user_id.as_str(), p.display_name.as_str()),
            ("alice", "Alicia")
        );
    }
    let published = channels_rx.try_recv().unwrap();
    assert!(
        published
            .participants
            .iter()
            .any(|p| p.display_name == "Alicia")
    );

    // The same name again, or a rename of someone not in voice, changes nothing.
    sfu.rename_peer("alice", "Alicia").await;
    sfu.rename_peer("carol", "Caroline").await;
    assert!(alice_ev.try_recv().is_err());
    assert!(channels_rx.try_recv().is_err());

    // Later joiners get the new name on the participant and on their stream.
    let (carol, _carol_ev, _carol_vrx) = join_peer("carol", 3);
    let joined = sfu.join_voice("lounge", carol).await;
    assert!(
        joined
            .participants
            .iter()
            .any(|p| p.display_name == "Alicia")
    );
    assert_eq!(joined.active_streams[0].owner_display_name, "Alicia");
}

#[tokio::test]
async fn closing_a_voice_room_removes_everyone_in_it() {
    let sfu = SfuRegistry::new();
    let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
    let (carol_peer, mut carol_ev, _carol_vrx) = join_peer("carol", 3);
    sfu.join_voice("lounge", alice_peer).await;
    sfu.join_voice("lounge", bob_peer).await;
    sfu.join_voice("lobby", carol_peer).await;
    let (mut rx, _) = sfu.subscribe_voice_channels().await;

    assert_eq!(sfu.close_voice_room("lounge").await, 2);
    assert_eq!(sfu.room_count().await, 1);
    assert_eq!(
        channel_updates(&mut rx),
        vec![("lounge".to_string(), vec![])]
    );
    // Nobody is left to leave, and the other room is untouched.
    assert_eq!(sfu.leave_voice("alice", 1).await, None);
    assert!(carol_ev.try_recv().is_err());
    assert_eq!(sfu.close_voice_room("lounge").await, 0);

    // The removed peers can join again.
    let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    let joined = sfu.join_voice("lobby", alice_peer).await;
    assert_eq!(joined.participants.len(), 2);
}

#[tokio::test]
async fn kicking_removes_a_peer_and_tells_them() {
    let sfu = SfuRegistry::new();
    let (alice_peer, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob_peer, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
    sfu.join_voice("lounge", alice_peer).await;
    sfu.join_voice("lounge", bob_peer).await;
    while alice_ev.try_recv().is_ok() {}
    while bob_ev.try_recv().is_ok() {}
    let (mut rx, _) = sfu.subscribe_voice_channels().await;

    assert_eq!(
        sfu.kick_from_voice("bob", "alice").await.as_deref(),
        Some("lounge")
    );
    let kicked = bob_ev.try_recv().unwrap();
    assert_eq!(kicked.channel_id, "lounge");
    assert!(matches!(
        kicked.event,
        Some(voice_room_event::Event::Kicked(VoiceKicked { by_user_id })) if by_user_id == "alice"
    ));
    assert!(matches!(
        alice_ev.try_recv().unwrap().event,
        Some(voice_room_event::Event::LeftUserId(uid)) if uid == "bob"
    ));
    let updates = channel_updates(&mut rx);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, "lounge");
    assert_eq!(updates[0].1.len(), 1);

    // Someone in no room cannot be kicked; the kicked peer can join again.
    assert_eq!(sfu.kick_from_voice("bob", "alice").await, None);
    let (bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
    assert_eq!(
        sfu.join_voice("lounge", bob_peer).await.participants.len(),
        2
    );
}

#[tokio::test]
async fn moving_tells_the_peer_which_channel_to_join() {
    let sfu = SfuRegistry::new();
    let (bob_peer, mut bob_ev, _bob_vrx) = join_peer("bob", 1);
    sfu.join_voice("lounge", bob_peer).await;
    while bob_ev.try_recv().is_ok() {}

    // Moving to the same channel is a no-op with no event.
    assert_eq!(
        sfu.move_voice_user("bob", "lounge", "alice")
            .await
            .as_deref(),
        Some("lounge")
    );
    assert!(bob_ev.try_recv().is_err());

    // Moving to another channel delivers VoiceMoved only to that peer.
    assert_eq!(
        sfu.move_voice_user("bob", "gaming", "alice")
            .await
            .as_deref(),
        Some("lounge")
    );
    let moved = bob_ev.try_recv().unwrap();
    assert_eq!(moved.channel_id, "lounge");
    assert!(matches!(
        moved.event,
        Some(voice_room_event::Event::Moved(VoiceMoved {
            target_channel_id,
            by_user_id,
        })) if target_channel_id == "gaming" && by_user_id == "alice"
    ));

    // Someone not in voice returns None.
    assert_eq!(sfu.move_voice_user("carol", "gaming", "alice").await, None);
}

#[tokio::test]
async fn stale_connection_disconnect_does_not_evict_reconnected_peer() {
    let sfu = SfuRegistry::new();
    let bob_sink = Arc::new(MockSink::default());
    let alice_old_sink = Arc::new(MockSink::default());
    let alice_new_sink = Arc::new(MockSink::default());

    let (bob_tx, _bob_ev) = mpsc::channel(16);
    let (alice_old_tx, _alice_old_ev) = mpsc::channel(16);
    let (alice_new_tx, _alice_new_ev) = mpsc::channel(16);
    let (bob_vtx, _bob_vrx) = mpsc::channel(16);
    let (alice_old_vtx, _alice_old_vrx) = mpsc::channel(16);
    let (alice_new_vtx, _alice_new_vrx) = mpsc::channel(16);

    let _bob = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 10,
                user_id: "bob".into(),
                display_name: "Bob".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: bob_sink.clone(),
                events_tx: bob_tx,
                video_tx: bob_vtx,
            },
        )
        .await;

    let alice_old = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 11,
                user_id: "alice".into(),
                display_name: "Alice".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: alice_old_sink,
                events_tx: alice_old_tx,
                video_tx: alice_old_vtx,
            },
        )
        .await;

    let alice_new = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 12,
                user_id: "alice".into(),
                display_name: "Alice".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: alice_new_sink,
                events_tx: alice_new_tx,
                video_tx: alice_new_vtx,
            },
        )
        .await;

    assert!(sfu.set_voice_state("alice", 11, true, true).await.is_none());
    let stale_pkt = build_audio_packet(
        alice_old.assigned_voice_track_id,
        AudioFlags::STEREO,
        1,
        b"stale",
    );
    assert!(
        sfu.forward_audio_datagram("alice", 11, stale_pkt)
            .await
            .rejected
    );
    assert!(sfu.leave_voice("alice", 11).await.is_none());

    let fresh_pkt = build_audio_packet(
        alice_new.assigned_voice_track_id,
        AudioFlags::STEREO,
        2,
        b"fresh",
    );
    let stats = sfu
        .forward_audio_datagram("alice", 12, fresh_pkt.clone())
        .await;
    assert_eq!(stats.delivered, 1);
    assert!(!stats.rejected);
    assert_eq!(bob_sink.take_all(), vec![fresh_pkt]);

    assert_eq!(
        sfu.leave_voice("alice", 12).await.as_deref(),
        Some("lounge")
    );
}

#[tokio::test]
async fn video_opt_in_fanout_paired_screen_audio_pli_and_slow_viewer_skip() {
    let sfu = SfuRegistry::new();
    let alice_sink = Arc::new(MockSink::default());
    let bob_sink = Arc::new(MockSink::default());
    let carol_sink = Arc::new(MockSink::default());

    let (alice_tx, mut alice_ev) = mpsc::channel(16);
    let (bob_tx, mut bob_ev) = mpsc::channel(16);
    let (carol_tx, _carol_ev) = mpsc::channel(16);
    let (alice_vtx, _alice_vrx) = mpsc::channel(16);
    let (bob_vtx, mut bob_vrx) = mpsc::channel(16);
    // Tiny 1-slot queue for Carol to simulate a congested/slow viewer.
    let (carol_vtx, mut carol_vrx) = mpsc::channel(1);

    let _alice = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 1,
                user_id: "alice".into(),
                display_name: "Alice".into(),
                self_muted: true, // Mic muted: screen audio must STILL forward!
                self_deafened: false,
                capabilities: None,
                sink: alice_sink,
                events_tx: alice_tx,
                video_tx: alice_vtx,
            },
        )
        .await;

    let _bob = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 2,
                user_id: "bob".into(),
                display_name: "Bob".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: bob_sink.clone(),
                events_tx: bob_tx,
                video_tx: bob_vtx,
            },
        )
        .await;

    let _carol = sfu
        .join_voice(
            "lounge",
            JoinVoicePeer {
                connection_id: 3,
                user_id: "carol".into(),
                display_name: "Carol".into(),
                self_muted: false,
                self_deafened: false,
                capabilities: None,
                sink: carol_sink.clone(),
                events_tx: carol_tx,
                video_tx: carol_vtx,
            },
        )
        .await;
    // Drain Join events on Alice & Bob.
    let _ = alice_ev.recv().await;
    let _ = alice_ev.recv().await;
    let _ = bob_ev.recv().await;

    // Alice starts a 1440p60 AV1 screen share with paired stereo game audio.
    let stream = sfu
        .start_video_stream(
            "alice",
            1,
            StartVideoStreamParams {
                kind: VideoStreamKind::VideoStreamScreen,
                codec: VideoCodec::Av1,
                width: 2560,
                height: 1440,
                fps_num: 60,
                chroma_444: true,
                with_audio: true,
            },
        )
        .await
        .unwrap();
    assert_ne!(stream.video_track_id, 0);
    assert_ne!(stream.audio_track_id, 0);

    let ev = bob_ev.recv().await.unwrap();
    assert!(matches!(
        ev.event,
        Some(voice_room_event::Event::StreamStarted(s)) if s.video_track_id == stream.video_track_id
    ));

    // Before anyone subscribes, GOP fanout delivers to 0 viewers (opt-in viewing).
    let gop0 = VideoGopHeader {
        codec: VideoCodecId::Av1,
        layer_id: 0,
        flags: VideoGopFlags::SCREEN_SHARE | VideoGopFlags::CHROMA_444,
        track_id: stream.video_track_id,
        gop_id: 0,
        width: 2560,
        height: 1440,
        fps_num: 60,
    };
    assert_eq!(
        sfu.forward_video_gop_start("alice", 1, gop0, encode_gop_header(gop0))
            .await
            .delivered,
        0
    );

    // Bob subscribes WITH audio; Alice immediately receives an IDR keyframe request (PLI).
    sfu.subscribe_video("bob", 2, stream.video_track_id, true)
        .await
        .unwrap();
    let pli = next_non_viewer_event(&mut alice_ev).unwrap();
    assert!(matches!(
        pli.event,
        Some(voice_room_event::Event::KeyframeRequestedTrackId(tid))
            if tid == stream.video_track_id
    ));

    // Immediate repeat PLI within 250ms cooldown is rate-limited.
    assert!(!sfu.request_keyframe("bob", 2, stream.video_track_id).await);

    // Carol subscribes WITHOUT audio.
    sfu.subscribe_video("carol", 3, stream.video_track_id, false)
        .await
        .unwrap();
    let _ = next_non_viewer_event(&mut alice_ev).unwrap();

    // Screen audio forwards ONLY to Bob (not Carol, even though Alice's mic is muted).
    let game_pkt = build_audio_packet(
        stream.audio_track_id,
        AudioFlags::STEREO | AudioFlags::SCREEN_AUDIO,
        1,
        b"game-audio-opus",
    );
    let audio_stats = sfu
        .forward_audio_datagram("alice", 1, game_pkt.clone())
        .await;
    assert_eq!(audio_stats.delivered, 1);
    assert_eq!(bob_sink.take_all(), vec![game_pkt]);
    assert!(carol_sink.take_all().is_empty());

    // Forward GOP 1 after PLI cooldown: Carol's 1-slot queue accepts StartGop, then overflows
    // on frame 0, skipping frame 1 AND automatically sending a recovery PLI to Alice.
    tokio::time::sleep(Duration::from_millis(260)).await;
    let gop1 = VideoGopHeader { gop_id: 1, ..gop0 };
    let start_stats = sfu
        .forward_video_gop_start("alice", 1, gop1, encode_gop_header(gop1))
        .await;
    assert_eq!(start_stats.delivered, 2);

    let f0 = VideoFrameHeader {
        frame_idx: 0,
        flags: VideoFrameFlags::KEYFRAME,
        pts_us: 0,
        payload_len: 5,
    };
    let f0_stats = sfu
        .forward_video_frame(
            "alice",
            1,
            stream.video_track_id,
            1,
            encode_frame_header(f0),
            Bytes::from_static(b"idr-0"),
        )
        .await;
    assert_eq!(f0_stats.delivered, 1);
    assert_eq!(f0_stats.dropped, 1);
    let overflow_pli = next_non_viewer_event(&mut alice_ev)
        .expect("first dropped frame on viewer overflow must trigger recovery PLI");
    assert!(matches!(
        overflow_pli.event,
        Some(voice_room_event::Event::KeyframeRequestedTrackId(tid))
            if tid == stream.video_track_id
    ));

    // Even if Carol drains StartGop now, remaining P-frame 1 of GOP 1 is still skipped cleanly.
    let _ = carol_vrx.try_recv().unwrap();
    let f1 = VideoFrameHeader {
        frame_idx: 1,
        flags: VideoFrameFlags::EMPTY,
        pts_us: 16_666,
        payload_len: 5,
    };
    let f1_stats = sfu
        .forward_video_frame(
            "alice",
            1,
            stream.video_track_id,
            1,
            encode_frame_header(f1),
            Bytes::from_static(b"pfr-1"),
        )
        .await;
    assert_eq!(f1_stats.delivered, 1);
    assert_eq!(f1_stats.dropped, 1);
    assert!(carol_vrx.try_recv().is_err());

    // On GOP 2 (fresh IDR), Carol automatically recovers and receives StartGop again.
    let gop2 = VideoGopHeader { gop_id: 2, ..gop0 };
    let gop2_stats = sfu
        .forward_video_gop_start("alice", 1, gop2, encode_gop_header(gop2))
        .await;
    assert_eq!(gop2_stats.delivered, 2);
    assert!(matches!(
        carol_vrx.try_recv().unwrap(),
        ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 2
    ));

    // Bob received StartGop(1), Frame(0), Frame(1), StartGop(2) without a single drop.
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 1
    ));
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::Frame { gop_id: 1, .. }
    ));
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::Frame { gop_id: 1, .. }
    ));
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 2
    ));

    // Alice disconnects -> stream stops automatically and Bob receives StreamStopped + TrackEnded.
    sfu.leave_voice("alice", 1).await;
    let stop_ev = bob_ev.recv().await.unwrap();
    assert!(matches!(
        stop_ev.event,
        Some(voice_room_event::Event::StreamStoppedTrackId(tid))
            if tid == stream.video_track_id
    ));
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::TrackEnded { track_id } if track_id == stream.video_track_id
    ));
}

fn screen_params() -> StartVideoStreamParams {
    StartVideoStreamParams {
        kind: VideoStreamKind::VideoStreamScreen,
        codec: VideoCodec::Av1,
        width: 1920,
        height: 1080,
        fps_num: 60,
        chroma_444: false,
        with_audio: false,
    }
}

fn gop_header(track_id: u32, gop_id: u32) -> VideoGopHeader {
    VideoGopHeader {
        codec: VideoCodecId::Av1,
        layer_id: 0,
        flags: VideoGopFlags::SCREEN_SHARE,
        track_id,
        gop_id,
        width: 1920,
        height: 1080,
        fps_num: 60,
    }
}

async fn forward_frame(sfu: &SfuRegistry, track_id: u32, gop_id: u32) -> ForwardStats {
    let hdr = VideoFrameHeader {
        frame_idx: 0,
        flags: VideoFrameFlags::EMPTY,
        pts_us: 0,
        payload_len: 5,
    };
    sfu.forward_video_frame(
        "alice",
        1,
        track_id,
        gop_id,
        encode_frame_header(hdr),
        Bytes::from_static(b"frame"),
    )
    .await
}

#[tokio::test]
async fn late_messages_of_an_older_gop_are_not_forwarded() {
    let sfu = SfuRegistry::new();
    let (alice, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob, _bob_ev, mut bob_vrx) = join_peer("bob", 2);
    sfu.join_voice("lounge", alice).await;
    sfu.join_voice("lounge", bob).await;
    let track = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap()
        .video_track_id;
    sfu.subscribe_video("bob", 2, track, false).await.unwrap();

    // GOP 2 starts before GOP 1, as when GOP 1's header is retransmitted.
    let gop2 = gop_header(track, 2);
    let gop1 = gop_header(track, 1);
    assert_eq!(
        sfu.forward_video_gop_start("alice", 1, gop2, encode_gop_header(gop2))
            .await
            .delivered,
        1
    );
    assert!(
        sfu.forward_video_gop_start("alice", 1, gop1, encode_gop_header(gop1))
            .await
            .rejected
    );
    assert!(
        sfu.forward_video_gop_start("alice", 1, gop2, encode_gop_header(gop2))
            .await
            .rejected,
        "a repeated GOP must not restart the viewer's stream"
    );

    // The tail of GOP 1 is dropped; GOP 2 keeps flowing.
    assert!(forward_frame(&sfu, track, 1).await.rejected);
    assert!(
        sfu.forward_video_gop_end("alice", 1, track, 1)
            .await
            .rejected
    );
    assert_eq!(forward_frame(&sfu, track, 2).await.delivered, 1);
    assert_eq!(
        sfu.forward_video_gop_end("alice", 1, track, 2)
            .await
            .delivered,
        1
    );

    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 2
    ));
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::Frame { gop_id: 2, .. }
    ));
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::EndGop { gop_id: 2, .. }
    ));
    assert!(bob_vrx.try_recv().is_err());
}

#[tokio::test]
async fn leaving_or_switching_voice_ends_the_viewers_watched_tracks() {
    let sfu = SfuRegistry::new();
    let (alice, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob, _bob_ev, mut bob_vrx) = join_peer("bob", 2);
    let (carol, _carol_ev, mut carol_vrx) = join_peer("carol", 3);
    sfu.join_voice("lounge", alice).await;
    sfu.join_voice("lounge", bob).await;
    sfu.join_voice("lounge", carol).await;
    let track = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap()
        .video_track_id;
    sfu.subscribe_video("bob", 2, track, false).await.unwrap();
    sfu.subscribe_video("carol", 3, track, false).await.unwrap();

    sfu.leave_voice("bob", 2).await;
    assert!(matches!(
        bob_vrx.try_recv().unwrap(),
        ViewerVideoMessage::TrackEnded { track_id } if track_id == track
    ));

    // Carol switches channel: the egress behind her previous room membership is told to
    // close the track.
    let (carol_elsewhere, _ev, _vrx) = join_peer("carol", 3);
    sfu.join_voice("other", carol_elsewhere).await;
    assert!(matches!(
        carol_vrx.try_recv().unwrap(),
        ViewerVideoMessage::TrackEnded { track_id } if track_id == track
    ));
}

#[tokio::test]
async fn owners_learn_who_watches_their_streams() {
    let sfu = SfuRegistry::new();
    let (alice, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
    let (carol, _carol_ev, _carol_vrx) = join_peer("carol", 3);
    for peer in [alice, bob, carol] {
        sfu.join_voice("lounge", peer).await;
    }
    let track = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap()
        .video_track_id;
    sfu.subscribe_video("bob", 2, track, false).await.unwrap();
    // Subscribing again changes nothing worth telling.
    sfu.subscribe_video("bob", 2, track, true).await.unwrap();
    sfu.subscribe_video("carol", 3, track, false).await.unwrap();
    sfu.unsubscribe_video("bob", 2, track).await.unwrap();
    sfu.leave_voice("carol", 3).await;

    let lists = viewer_events(&mut alice_ev, track);
    let expected: [&[&str]; 5] = [&[], &["bob"], &["bob", "carol"], &["carol"], &[]];
    assert_eq!(lists, expected);
    assert!(
        viewer_events(&mut bob_ev, track).is_empty(),
        "only the owner hears who watches"
    );
}

#[tokio::test]
async fn switching_a_streams_audio_leaves_its_video_alone() {
    let sfu = SfuRegistry::new();
    let (alice, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (mut bob, _bob_ev, _) = join_peer("bob", 2);
    let (video_tx, mut bob_vrx) = mpsc::channel(2);
    bob.video_tx = video_tx;
    sfu.join_voice("lounge", alice).await;
    sfu.join_voice("lounge", bob).await;
    let params = StartVideoStreamParams {
        with_audio: true,
        ..screen_params()
    };
    let stream = sfu.start_video_stream("alice", 1, params).await.unwrap();
    let track = stream.video_track_id;
    sfu.subscribe_video("bob", 2, track, true).await.unwrap();

    // Bob's queue has no room for the second frame, so he skips the rest of the GOP.
    start_gop(&sfu, track, 1).await;
    assert_eq!(forward_frame(&sfu, track, 1).await.delivered, 1);
    assert_eq!(forward_frame(&sfu, track, 1).await.dropped, 1);
    while bob_vrx.try_recv().is_ok() {}
    while alice_ev.try_recv().is_ok() {}
    // A keyframe request would no longer be held back.
    tokio::time::sleep(PLI_MIN_INTERVAL + Duration::from_millis(50)).await;

    let flags = AudioFlags::STEREO | AudioFlags::SCREEN_AUDIO;
    let audio = build_audio_packet(stream.audio_track_id, flags, 1, b"game");
    for include_audio in [false, true] {
        let info = sfu.subscribe_video("bob", 2, track, include_audio).await;
        assert_eq!(info, Ok(stream.clone()));
        let stats = sfu.forward_audio_datagram("alice", 1, audio.clone()).await;
        assert_eq!(stats.delivered, usize::from(include_audio));
        assert!(!stats.rejected);
        assert!(
            alice_ev.try_recv().is_err(),
            "the streamer needs no keyframe request or viewer list"
        );
        assert_eq!(
            forward_frame(&sfu, track, 1).await.dropped,
            1,
            "frames that build on a skipped one stay skipped"
        );
    }
}

#[tokio::test]
async fn track_ended_waits_for_room_in_a_full_viewer_queue() {
    let sfu = SfuRegistry::new();
    let (alice, _alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (mut bob, _bob_ev, _) = join_peer("bob", 2);
    let (bob_vtx, mut bob_vrx) = mpsc::channel(1);
    bob.video_tx = bob_vtx;
    sfu.join_voice("lounge", alice).await;
    sfu.join_voice("lounge", bob).await;
    let track = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap()
        .video_track_id;
    sfu.subscribe_video("bob", 2, track, false).await.unwrap();

    // StartGop fills Bob's one-slot queue, then the stream stops.
    let gop = gop_header(track, 1);
    sfu.forward_video_gop_start("alice", 1, gop, encode_gop_header(gop))
        .await;
    sfu.stop_video_stream("alice", 1, track).await.unwrap();

    assert!(matches!(
        bob_vrx.recv().await.unwrap(),
        ViewerVideoMessage::StartGop { .. }
    ));
    let ended = tokio::time::timeout(Duration::from_secs(1), bob_vrx.recv())
        .await
        .expect("TrackEnded must arrive once the queue has room")
        .unwrap();
    assert!(matches!(
        ended,
        ViewerVideoMessage::TrackEnded { track_id } if track_id == track
    ));
}

#[tokio::test]
async fn join_and_state_updates_preserve_peer_capabilities() {
    let sfu = SfuRegistry::new();
    let alice_caps = ClientCapabilities {
        supported_video_decoders: vec![
            VideoCodec::Av1 as i32,
            VideoCodec::Hevc as i32,
            VideoCodec::H264 as i32,
        ],
        supported_video_encoders: vec![VideoCodec::Av1 as i32],
        max_audio_bitrate_kbps: 510,
    };
    let bob_caps = ClientCapabilities {
        supported_video_decoders: vec![VideoCodec::H264 as i32],
        supported_video_encoders: vec![VideoCodec::H264 as i32],
        max_audio_bitrate_kbps: 256,
    };

    let (mut alice_peer, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    alice_peer.capabilities = Some(alice_caps.clone());
    let alice_join = sfu.join_voice("lounge", alice_peer).await;
    assert_eq!(
        alice_join.participants[0].capabilities,
        Some(alice_caps.clone())
    );

    let (mut bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
    bob_peer.capabilities = Some(bob_caps.clone());
    let bob_join = sfu.join_voice("lounge", bob_peer).await;
    let bob_view_of_alice = bob_join
        .participants
        .iter()
        .find(|p| p.user_id == "alice")
        .unwrap();
    assert_eq!(bob_view_of_alice.capabilities, Some(alice_caps.clone()));

    let joined_ev = alice_ev.recv().await.unwrap();
    match joined_ev.event {
        Some(voice_room_event::Event::Joined(p)) => {
            assert_eq!(p.user_id, "bob");
            assert_eq!(p.capabilities, Some(bob_caps.clone()));
        }
        other => panic!("expected Joined event, got {other:?}"),
    }

    // Mute/deafen updates must preserve advertised capabilities.
    let updated = sfu.set_voice_state("bob", 2, true, false).await.unwrap();
    assert_eq!(updated.capabilities, Some(bob_caps.clone()));
    let state_ev = alice_ev.recv().await.unwrap();
    match state_ev.event {
        Some(voice_room_event::Event::StateUpdated(p)) => {
            assert_eq!(p.user_id, "bob");
            assert!(p.self_muted);
            assert_eq!(p.capabilities, Some(bob_caps.clone()));
        }
        other => panic!("expected StateUpdated event, got {other:?}"),
    }

    let (_rx, snapshot) = sfu.subscribe_voice_channels().await;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(
        snapshot[0]
            .participants
            .iter()
            .find(|p| p.user_id == "bob")
            .unwrap()
            .capabilities,
        Some(bob_caps)
    );
}

async fn forward_frame_of(
    sfu: &SfuRegistry,
    track_id: u32,
    gop_id: u32,
    len: usize,
) -> ForwardStats {
    let hdr = VideoFrameHeader {
        frame_idx: 0,
        flags: VideoFrameFlags::EMPTY,
        pts_us: 0,
        payload_len: len as u32,
    };
    sfu.forward_video_frame(
        "alice",
        1,
        track_id,
        gop_id,
        encode_frame_header(hdr),
        Bytes::from(vec![0u8; len]),
    )
    .await
}

async fn start_gop(sfu: &SfuRegistry, track_id: u32, gop_id: u32) -> ForwardStats {
    let gop = gop_header(track_id, gop_id);
    sfu.forward_video_gop_start("alice", 1, gop, encode_gop_header(gop))
        .await
}

#[tokio::test]
async fn video_over_the_egress_limit_skips_gops_while_voice_goes_out() {
    // 8 Mbps: 1 MB per second, and a 1 MB bucket.
    let sfu = SfuRegistry::with_egress_budget(Arc::new(EgressBudget::new(8)));
    let (alice, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
    let (bob, _bob_ev, _bob_vrx) = join_peer("bob", 2);
    let (carol, _carol_ev, _carol_vrx) = join_peer("carol", 3);
    sfu.join_voice("lounge", alice).await;
    let bob_voice = sfu.join_voice("lounge", bob).await.assigned_voice_track_id;
    sfu.join_voice("lounge", carol).await;
    let track = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap()
        .video_track_id;
    sfu.subscribe_video("bob", 2, track, false).await.unwrap();
    sfu.subscribe_video("carol", 3, track, false).await.unwrap();
    // Let the subscriptions' keyframe requests stop holding back the next one.
    tokio::time::sleep(PLI_MIN_INTERVAL + Duration::from_millis(50)).await;
    while alice_ev.try_recv().is_ok() {}

    // A frame larger than the bucket reaches one viewer, who overdraws it; the other
    // skips the rest of the GOP, and so does the first one while the debt lasts.
    assert_eq!(start_gop(&sfu, track, 1).await.delivered, 2);
    let big = forward_frame_of(&sfu, track, 1, 1_200_000).await;
    assert_eq!((big.delivered, big.dropped), (1, 1));
    let next = forward_frame_of(&sfu, track, 1, 1000).await;
    assert_eq!((next.delivered, next.dropped), (0, 2));
    assert!(
        next_non_viewer_event(&mut alice_ev).is_none(),
        "no keyframe request: a keyframe would only cost more"
    );

    // Voice still goes out, deeper into debt.
    let voice = sfu
        .forward_audio_datagram(
            "bob",
            2,
            build_audio_packet(bob_voice, AudioFlags::EMPTY, 1, &[0; 100]),
        )
        .await;
    assert_eq!(voice.delivered, 2);

    // Once the 200 kB debt is repaid, both viewers get the next GOP.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(start_gop(&sfu, track, 2).await.delivered, 2);
    assert_eq!(forward_frame_of(&sfu, track, 2, 1000).await.delivered, 2);
}

#[tokio::test]
async fn viewers_are_refused_once_watched_streams_would_exceed_the_egress_limit() {
    // 8 Mbps: 1 MB per second.
    let sfu = SfuRegistry::with_egress_budget(Arc::new(EgressBudget::new(8)));
    let mut receivers = Vec::new();
    for (i, user) in ["alice", "bob", "carol", "dave"].into_iter().enumerate() {
        let (peer, events, video) = join_peer(user, i as u64 + 1);
        sfu.join_voice("lounge", peer).await;
        receivers.push((events, video));
    }
    let track = sfu
        .start_video_stream("alice", 1, screen_params())
        .await
        .unwrap()
        .video_track_id;
    sfu.subscribe_video("bob", 2, track, false).await.unwrap();

    // 800 kB in the meter's first window reads as about 400 kB per second.
    start_gop(&sfu, track, 1).await;
    forward_frame_of(&sfu, track, 1, 800_000).await;

    // Bob's 400 kB/s plus Carol's fits in 1 MB/s; Dave's would not.
    sfu.subscribe_video("carol", 3, track, false).await.unwrap();
    assert_eq!(
        sfu.subscribe_video("dave", 4, track, false).await,
        Err(SfuError::EgressLimitReached)
    );
    // Changing an existing subscription adds no viewer.
    sfu.subscribe_video("bob", 2, track, true).await.unwrap();
    // A viewer leaving makes room.
    sfu.unsubscribe_video("carol", 3, track).await.unwrap();
    sfu.subscribe_video("dave", 4, track, false).await.unwrap();
}
