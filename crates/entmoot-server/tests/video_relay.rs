mod common;

use std::time::Duration;

use common::{TestServer, first_channel, rejection_code};
use entmoot_client_core::{
    ClientError, ClientIdentity, ClientSession, ServerEvent, negotiate_codec_for_participants,
};
use entmoot_proto::media::{
    AudioCodecId, AudioFlags, AudioPacketHeader, VideoCodecId, VideoFrameFlags, VideoFrameHeader,
    VideoGopFlags, VideoGopHeader,
};
use entmoot_proto::wire::{
    ChannelKind, ClientCapabilities, StartVideoStreamRequest, VideoCodec, VideoStreamKind,
    VoiceRoomEvent, voice_room_event,
};
use tokio::time::timeout;

/// Next voice room event, skipping the voice channel participant updates every client gets.
async fn recv_voice_event(session: &mut ClientSession) -> VoiceRoomEvent {
    loop {
        match timeout(Duration::from_secs(2), session.next_event())
            .await
            .expect("timed out waiting for voice room event")
            .expect("event stream closed unexpectedly")
        {
            // Viewer counts for the stream's owner are not what these tests wait for.
            ServerEvent::VoiceRoom(VoiceRoomEvent {
                event: Some(voice_room_event::Event::StreamViewers(_)),
                ..
            })
            | ServerEvent::VoiceChannelParticipants(_)
            | ServerEvent::UserUpdated(_) => {}
            ServerEvent::VoiceRoom(ev) => return ev,
            other => panic!("expected ServerEvent::VoiceRoom, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn zero_decode_quic_gop_video_opt_in_pli_screen_audio_and_stale_gop_reset() {
    let server = TestServer::start("VideoRelay").await;
    let mut alice = server.connect_owner("Alice").await;
    let member_uri = server.invite(&mut alice, 2).await;
    let mut bob = server
        .connect(&member_uri, &ClientIdentity::generate(), "Bob")
        .await;
    let mut carol = server
        .connect(&member_uri, &ClientIdentity::generate(), "Carol")
        .await;

    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);

    // Alice (mic-muted) and Bob join voice first.
    let _ = alice
        .join_voice(&voice_channel.id, true, false)
        .await
        .unwrap();
    let _ = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let _ = recv_voice_event(&mut alice).await; // Bob joined

    // 1. Alice starts a 1440p60 AV1 4:4:4 screen share with paired stereo game audio.
    let stream = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamScreen as i32,
            codec: VideoCodec::Av1 as i32,
            width: 2560,
            height: 1440,
            fps_num: 60,
            chroma_444: true,
            with_audio: true,
        })
        .await
        .unwrap();
    assert_ne!(stream.video_track_id, 0);
    assert_ne!(stream.audio_track_id, 0);

    let bob_ev = recv_voice_event(&mut bob).await;
    assert!(matches!(
        bob_ev.event,
        Some(voice_room_event::Event::StreamStarted(ref s))
            if s.video_track_id == stream.video_track_id && s.audio_track_id == stream.audio_track_id
    ));

    // Carol joins AFTER the stream started and sees it in JoinVoiceResponse::active_streams.
    let carol_join = carol
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    assert_eq!(carol_join.active_streams.len(), 1);
    assert_eq!(
        carol_join.active_streams[0].video_track_id,
        stream.video_track_id
    );
    let _ = recv_voice_event(&mut alice).await; // Carol joined
    let _ = recv_voice_event(&mut bob).await; // Carol joined

    let alice_video = alice.video_transport();
    let bob_video = bob.video_transport();
    let carol_video = carol.video_transport();

    // 2. Opt-in viewing: GOP 0 sent before any subscriber arrives is NOT forwarded to Bob or Carol.
    let base_gop = VideoGopHeader {
        codec: VideoCodecId::Av1,
        layer_id: 0,
        flags: VideoGopFlags::SCREEN_SHARE | VideoGopFlags::CHROMA_444,
        track_id: stream.video_track_id,
        gop_id: 0,
        width: 2560,
        height: 1440,
        fps_num: 60,
    };
    let mut gop0 = alice_video.open_gop_stream(base_gop).await.unwrap();
    let unsub_payload = vec![0xAAu8; 4096];
    gop0.send_frame(
        VideoFrameHeader {
            frame_idx: 0,
            flags: VideoFrameFlags::KEYFRAME,
            pts_us: 0,
            payload_len: unsub_payload.len() as u32,
        },
        &unsub_payload,
    )
    .await
    .unwrap();
    gop0.finish();

    assert!(
        timeout(Duration::from_millis(80), bob_video.accept_gop_stream())
            .await
            .is_err(),
        "unsubscribed viewer Bob must not receive video streams"
    );

    // 3. Bob subscribes WITH audio -> Alice immediately receives automatic PLI keyframe request.
    let sub_info = bob
        .subscribe_video(stream.video_track_id, true)
        .await
        .unwrap();
    assert_eq!(sub_info.video_track_id, stream.video_track_id);

    let pli_ev = recv_voice_event(&mut alice).await;
    assert!(matches!(
        pli_ev.event,
        Some(voice_room_event::Event::KeyframeRequestedTrackId(tid))
            if tid == stream.video_track_id
    ));

    // 4. Alice sends GOP 1 (128 KiB IDR keyframe + 32 KiB P-frame); Bob receives exact bytes.
    let gop1_hdr = VideoGopHeader {
        gop_id: 1,
        ..base_gop
    };
    let mut gop1_tx = alice_video.open_gop_stream(gop1_hdr).await.unwrap();
    let idr_payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
    let p_payload: Vec<u8> = (0..(32 * 1024)).map(|i| ((i * 7) % 251) as u8).collect();

    let idr_hdr = VideoFrameHeader {
        frame_idx: 0,
        flags: VideoFrameFlags::KEYFRAME,
        pts_us: 16_666,
        payload_len: idr_payload.len() as u32,
    };
    let p_hdr = VideoFrameHeader {
        frame_idx: 1,
        flags: VideoFrameFlags::EMPTY,
        pts_us: 33_333,
        payload_len: p_payload.len() as u32,
    };
    gop1_tx.send_frame(idr_hdr, &idr_payload).await.unwrap();
    gop1_tx.send_frame(p_hdr, &p_payload).await.unwrap();
    gop1_tx.finish();

    let mut gop1_rx = timeout(Duration::from_secs(2), bob_video.accept_gop_stream())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gop1_rx.header(), gop1_hdr);

    let (rx_idr_hdr, rx_idr_bytes) = timeout(Duration::from_secs(2), gop1_rx.recv_frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(rx_idr_hdr, idr_hdr);
    assert_eq!(rx_idr_bytes.as_ref(), idr_payload.as_slice());

    let (rx_p_hdr, rx_p_bytes) = timeout(Duration::from_secs(2), gop1_rx.recv_frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(rx_p_hdr, p_hdr);
    assert_eq!(rx_p_bytes.as_ref(), p_payload.as_slice());

    assert!(
        timeout(Duration::from_secs(2), gop1_rx.recv_frame())
            .await
            .unwrap()
            .unwrap()
            .is_none(),
        "completed GOP stream must end with clean EOF"
    );

    // Carol (not subscribed) still received no video stream.
    assert!(
        timeout(Duration::from_millis(60), carol_video.accept_gop_stream())
            .await
            .is_err()
    );

    // 5. Paired screen/game audio forwards ONLY to subscribed Bob (even while Alice's mic is muted).
    let game_hdr = AudioPacketHeader {
        flags: AudioFlags::STEREO | AudioFlags::SCREEN_AUDIO,
        codec: AudioCodecId::Opus,
        track_id: stream.audio_track_id,
        seq: 1,
        timestamp_us: 20_000,
    };
    alice
        .send_audio_datagram(game_hdr, b"stereo-game-opus-256k")
        .unwrap();

    let (rx_audio_hdr, rx_audio_body) = timeout(Duration::from_secs(2), bob.recv_audio_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rx_audio_hdr, game_hdr);
    assert_eq!(rx_audio_body.as_ref(), b"stereo-game-opus-256k");
    assert!(
        timeout(Duration::from_millis(60), carol.recv_audio_datagram())
            .await
            .is_err(),
        "unsubscribed Carol must not receive paired screen audio"
    );

    // Bob mutes the stream: its audio stops at the server. Unmuting brings it back. Neither
    // costs Alice a keyframe.
    for include_audio in [false, true] {
        bob.subscribe_video(stream.video_track_id, include_audio)
            .await
            .unwrap();
        alice
            .send_audio_datagram(game_hdr, b"stereo-game-opus-256k")
            .unwrap();
        let received = timeout(Duration::from_millis(200), bob.recv_audio_datagram()).await;
        assert_eq!(received.is_ok(), include_audio);
    }
    assert!(
        timeout(Duration::from_millis(60), recv_voice_event(&mut alice))
            .await
            .is_err(),
        "switching the audio must not ask for a keyframe"
    );

    // 6. Stale GOP cancellation: opening GOP 3 while GOP 2 is still unfinished resets GOP 2.
    let gop2_hdr = VideoGopHeader {
        gop_id: 2,
        ..base_gop
    };
    let mut gop2_tx = alice_video.open_gop_stream(gop2_hdr).await.unwrap();
    gop2_tx
        .send_frame(
            VideoFrameHeader {
                frame_idx: 0,
                flags: VideoFrameFlags::KEYFRAME,
                pts_us: 50_000,
                payload_len: 4,
            },
            b"gop2",
        )
        .await
        .unwrap();

    let mut gop2_rx = timeout(Duration::from_secs(2), bob_video.accept_gop_stream())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gop2_rx.header().gop_id, 2);
    let _ = gop2_rx.recv_frame().await.unwrap().unwrap();

    // Now Alice opens GOP 3 BEFORE finishing GOP 2.
    let gop3_hdr = VideoGopHeader {
        gop_id: 3,
        ..base_gop
    };
    let mut gop3_tx = alice_video.open_gop_stream(gop3_hdr).await.unwrap();
    gop3_tx
        .send_frame(
            VideoFrameHeader {
                frame_idx: 0,
                flags: VideoFrameFlags::KEYFRAME,
                pts_us: 66_666,
                payload_len: 4,
            },
            b"gop3",
        )
        .await
        .unwrap();
    gop3_tx.finish();

    let mut gop3_rx = timeout(Duration::from_secs(2), bob_video.accept_gop_stream())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(gop3_rx.header().gop_id, 3);
    let (_, gop3_bytes) = gop3_rx.recv_frame().await.unwrap().unwrap();
    assert_eq!(gop3_bytes.as_ref(), b"gop3");

    // Stale GOP 2 stream must be reset by the SFU egress task.
    let stale_res = timeout(Duration::from_secs(2), gop2_rx.recv_frame())
        .await
        .expect("stale GOP stream should be reset promptly");
    assert!(
        matches!(stale_res, Err(ClientError::StreamRead(_))),
        "expected StreamRead reset error on superseded GOP 2, got {stale_res:?}"
    );
    drop(gop2_tx);

    // 7. Authorization & PLI checks:
    //    - Bob cannot stop Alice's video stream.
    let forbidden = bob
        .stop_video_stream(stream.video_track_id)
        .await
        .unwrap_err();
    assert!(matches!(
        forbidden,
        ClientError::ServerRejected { ref code, .. } if code == "FORBIDDEN"
    ));

    //    - Carol spoofing Alice's track_id on a GOP uni-stream is rejected by SFU.
    let mut spoof_tx = carol_video
        .open_gop_stream(VideoGopHeader {
            gop_id: 99,
            ..base_gop
        })
        .await
        .unwrap();
    let _ = spoof_tx
        .send_frame(
            VideoFrameHeader {
                frame_idx: 0,
                flags: VideoFrameFlags::KEYFRAME,
                pts_us: 0,
                payload_len: 5,
            },
            b"spoof",
        )
        .await;
    spoof_tx.finish();
    assert!(
        timeout(Duration::from_millis(80), bob_video.accept_gop_stream())
            .await
            .is_err(),
        "spoofed GOP stream from non-owner Carol must be rejected"
    );

    //    - Manual PLI from subscribed Bob after cooldown reaches Alice.
    tokio::time::sleep(Duration::from_millis(260)).await;
    bob.request_keyframe(stream.video_track_id).await.unwrap();
    let manual_pli = recv_voice_event(&mut alice).await;
    assert!(matches!(
        manual_pli.event,
        Some(voice_room_event::Event::KeyframeRequestedTrackId(tid))
            if tid == stream.video_track_id
    ));

    // 8. Alice stops her stream -> Bob receives StreamStoppedTrackId.
    alice
        .stop_video_stream(stream.video_track_id)
        .await
        .unwrap();
    let stop_ev = recv_voice_event(&mut bob).await;
    assert!(matches!(
        stop_ev.event,
        Some(voice_room_event::Event::StreamStoppedTrackId(tid))
            if tid == stream.video_track_id
    ));

    alice.close().await;
    bob.close().await;
    carol.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn voice_participants_relay_capabilities_for_codec_negotiation() {
    use entmoot_video::{EncoderBackendKind, ProbedEncoder, VideoCapabilities};

    let server = TestServer::start("CodecNegotiation").await;

    let alice_id = ClientIdentity::generate();
    let bob_id = ClientIdentity::generate();
    let carol_id = ClientIdentity::generate();

    let alice_wire_caps = ClientCapabilities {
        supported_video_decoders: vec![
            VideoCodec::Av1 as i32,
            VideoCodec::Hevc as i32,
            VideoCodec::H264 as i32,
        ],
        supported_video_encoders: vec![
            VideoCodec::Av1 as i32,
            VideoCodec::Hevc as i32,
            VideoCodec::H264 as i32,
        ],
        max_audio_bitrate_kbps: 510,
    };
    let bob_wire_caps = ClientCapabilities {
        supported_video_decoders: vec![VideoCodec::Hevc as i32, VideoCodec::H264 as i32],
        supported_video_encoders: vec![VideoCodec::H264 as i32],
        max_audio_bitrate_kbps: 510,
    };
    // Include duplicate and unknown enum values to verify server sanitization on the wire.
    let carol_wire_caps = ClientCapabilities {
        supported_video_decoders: vec![VideoCodec::H264 as i32, 99, VideoCodec::H264 as i32],
        supported_video_encoders: vec![VideoCodec::H264 as i32],
        max_audio_bitrate_kbps: 256,
    };

    let owner_uri = server.owner_uri();
    let mut alice = ClientSession::connect(&owner_uri, &alice_id, "Alice", alice_wire_caps.clone())
        .await
        .unwrap();
    let member_uri = server.invite(&mut alice, 2).await;
    let mut bob = ClientSession::connect(&member_uri, &bob_id, "Bob", bob_wire_caps.clone())
        .await
        .unwrap();
    let mut carol = ClientSession::connect(&member_uri, &carol_id, "Carol", carol_wire_caps)
        .await
        .unwrap();

    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);

    let alice_local_caps = VideoCapabilities {
        encoders: vec![
            ProbedEncoder {
                codec: VideoCodecId::Av1,
                backend: EncoderBackendKind::Vaapi,
                ffmpeg_name: "av1_vaapi".into(),
            },
            ProbedEncoder {
                codec: VideoCodecId::Hevc,
                backend: EncoderBackendKind::Vaapi,
                ffmpeg_name: "hevc_vaapi".into(),
            },
            ProbedEncoder {
                codec: VideoCodecId::H264,
                backend: EncoderBackendKind::Vaapi,
                ffmpeg_name: "h264_vaapi".into(),
            },
        ],
        decoders: Vec::new(),
    };

    let alice_self_id = alice.self_user().id.clone();

    // 1. Alice joins alone -> negotiates AV1.
    let alice_join = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let mut alice_room_peers = alice_join.participants;
    assert_eq!(
        alice_room_peers[0].capabilities,
        Some(alice_wire_caps.clone())
    );
    assert_eq!(
        negotiate_codec_for_participants(&alice_local_caps, &alice_room_peers, &alice_self_id),
        VideoCodecId::Av1
    );

    // 2. Bob (HEVC + H.264) joins -> Bob sees Alice's caps in JoinVoiceResponse, Alice receives
    //    Bob's caps in VoiceRoomEvent::Joined and negotiates HEVC.
    let bob_join = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let bob_sees_alice = bob_join
        .participants
        .iter()
        .find(|p| p.user_id == alice_self_id)
        .unwrap();
    assert_eq!(bob_sees_alice.capabilities, Some(alice_wire_caps));

    let bob_joined_ev = recv_voice_event(&mut alice).await;
    let bob_peer = match bob_joined_ev.event {
        Some(voice_room_event::Event::Joined(p)) => p,
        other => panic!("expected Joined for Bob, got {other:?}"),
    };
    assert_eq!(bob_peer.capabilities, Some(bob_wire_caps.clone()));
    alice_room_peers.push(bob_peer);
    assert_eq!(
        negotiate_codec_for_participants(&alice_local_caps, &alice_room_peers, &alice_self_id),
        VideoCodecId::Hevc
    );

    // 3. Voice state updates must preserve Bob's capabilities.
    bob.set_voice_state(true, false).await.unwrap();
    let state_ev = recv_voice_event(&mut alice).await;
    match state_ev.event {
        Some(voice_room_event::Event::StateUpdated(p)) => {
            assert!(p.self_muted);
            assert_eq!(p.capabilities, Some(bob_wire_caps));
            if let Some(slot) = alice_room_peers.iter_mut().find(|e| e.user_id == p.user_id) {
                *slot = p;
            }
        }
        other => panic!("expected StateUpdated for Bob, got {other:?}"),
    }
    assert_eq!(
        negotiate_codec_for_participants(&alice_local_caps, &alice_room_peers, &alice_self_id),
        VideoCodecId::Hevc
    );

    // 4. Carol (H.264 only, with duplicate & unknown codec values) joins -> server sanitizes
    //    her capabilities and Alice negotiates H.264.
    let _ = carol
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let carol_joined_ev = recv_voice_event(&mut alice).await;
    let carol_peer = match carol_joined_ev.event {
        Some(voice_room_event::Event::Joined(p)) => p,
        other => panic!("expected Joined for Carol, got {other:?}"),
    };
    assert_eq!(
        carol_peer.capabilities,
        Some(ClientCapabilities {
            supported_video_decoders: vec![VideoCodec::H264 as i32],
            supported_video_encoders: vec![VideoCodec::H264 as i32],
            max_audio_bitrate_kbps: 256,
        })
    );
    let carol_uid = carol_peer.user_id.clone();
    alice_room_peers.push(carol_peer);
    assert_eq!(
        negotiate_codec_for_participants(&alice_local_caps, &alice_room_peers, &alice_self_id),
        VideoCodecId::H264
    );

    // 5. Carol leaves -> Alice negotiates HEVC again with only Bob left.
    carol.leave_voice().await.unwrap();
    let left_ev = recv_voice_event(&mut alice).await;
    assert!(matches!(
        left_ev.event,
        Some(voice_room_event::Event::LeftUserId(ref uid)) if uid == &carol_uid
    ));
    alice_room_peers.retain(|p| p.user_id != carol_uid);
    assert_eq!(
        negotiate_codec_for_participants(&alice_local_caps, &alice_room_peers, &alice_self_id),
        VideoCodecId::Hevc
    );

    alice.close().await;
    bob.close().await;
    carol.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn viewers_are_refused_over_the_egress_limit() {
    // 1 Mbps: 125 kB per second.
    let server = TestServer::start_with("EgressLimit", |config| config.max_egress_mbps = 1).await;
    let mut alice = server.connect_owner("Alice").await;
    let member_uri = server.invite(&mut alice, 1).await;
    let mut bob = server
        .connect(&member_uri, &ClientIdentity::generate(), "Bob")
        .await;
    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);
    alice
        .join_voice(&voice_channel.id, true, false)
        .await
        .unwrap();
    bob.join_voice(&voice_channel.id, true, false)
        .await
        .unwrap();

    let stream = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamScreen as i32,
            codec: VideoCodec::H264 as i32,
            width: 1920,
            height: 1080,
            fps_num: 60,
            chroma_444: false,
            with_audio: false,
        })
        .await
        .unwrap();

    // 1 MB in the first seconds is far more than one viewer's 125 kB/s.
    let mut gop = alice
        .video_transport()
        .open_gop_stream(VideoGopHeader {
            codec: VideoCodecId::H264,
            layer_id: 0,
            flags: VideoGopFlags::SCREEN_SHARE,
            track_id: stream.video_track_id,
            gop_id: 1,
            width: 1920,
            height: 1080,
            fps_num: 60,
        })
        .await
        .unwrap();
    let payload = vec![0x5Au8; 100_000];
    for frame_idx in 0..10 {
        let header = VideoFrameHeader {
            frame_idx,
            flags: if frame_idx == 0 {
                VideoFrameFlags::KEYFRAME
            } else {
                VideoFrameFlags::EMPTY
            },
            pts_us: u64::from(frame_idx) * 16_666,
            payload_len: payload.len() as u32,
        };
        gop.send_frame(header, &payload).await.unwrap();
    }

    // The server reads the frames on its own time: Bob may still get in until it has.
    let refused = timeout(Duration::from_secs(5), async {
        loop {
            match bob.subscribe_video(stream.video_track_id, false).await {
                Ok(_) => {
                    bob.unsubscribe_video(stream.video_track_id).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                refused => return rejection_code(refused),
            }
        }
    })
    .await
    .expect("Bob was never refused");
    assert_eq!(refused, "EGRESS_LIMIT");

    gop.finish();
    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}
