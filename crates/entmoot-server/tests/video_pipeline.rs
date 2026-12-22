mod common;

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::Duration;

use common::{TestServer, first_channel};
use entmoot_audio::{
    AudioMixer, CaptureStream, FrameDurationMode, JitterBufferConfig, StopHandle, StreamTelemetry,
};
use entmoot_client_core::{
    AttachedStreamAudio, ClientIdentity, ClientSession, ServerEvent, VideoPublishEngine,
    VideoPublishStartParams, VideoViewerManager, capabilities_to_proto, proto_codec_from_video,
};
use entmoot_proto::media::{
    AudioFlags, VideoFrameFlags, VideoFrameHeader, VideoGopFlags, VideoGopHeader,
};
use entmoot_proto::wire::{
    ChannelKind, ClientCapabilities, StartVideoStreamRequest, VideoStreamKind, voice_room_event,
};
use entmoot_video::{
    CaptureSessionInfo, CaptureStopHandle, LatestCaptureSlot, PixelFormat, ScreenCaptureStream,
    VideoCaptureStream, VideoEncoderConfig, VideoFrame, open_encoder, probe_capabilities,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout};

struct NoopCaptureStop;
impl CaptureStopHandle for NoopCaptureStop {}

struct NoopAudioStop;
impl StopHandle for NoopAudioStop {}

fn synthetic_bgra_frame(width: u32, height: u32, frame_idx: u32) -> VideoFrame {
    let mut frame = VideoFrame::new_bgra(width, height, u64::from(frame_idx) * 16_666);
    let stride = frame.strides[0];
    let shift = (frame_idx * 23) as usize;
    for y in 0..height as usize {
        let row = &mut frame.planes[0][y * stride..y * stride + width as usize * 4];
        for x in 0..width as usize {
            let px = x * 4;
            row[px] = ((x * 2 + shift) % 256) as u8;
            row[px + 1] = ((y * 3 + shift) % 256) as u8;
            row[px + 2] = (((x ^ y) + shift) % 256) as u8;
            row[px + 3] = 255;
        }
    }
    frame
}

/// Connects Alice, the owner, and Bob, a member she invites, both advertising `caps`.
async fn connect_pair(
    server: &TestServer,
    caps: ClientCapabilities,
) -> (ClientSession, ClientSession) {
    let mut alice = ClientSession::connect(
        &server.owner_uri(),
        &ClientIdentity::generate(),
        "Alice",
        caps.clone(),
    )
    .await
    .unwrap();
    let bob_uri = server.invite(&mut alice, 1).await;
    let bob = ClientSession::connect(&bob_uri, &ClientIdentity::generate(), "Bob", caps)
        .await
        .unwrap();
    (alice, bob)
}

#[tokio::test]
async fn end_to_end_screen_share_encode_quic_sfu_decode_static_pli_and_game_audio() {
    let caps = probe_capabilities();
    let Some(probed_enc) = caps.encoders.first() else {
        // This machine has no working encoders; skip gracefully.
        return;
    };
    let codec = probed_enc.codec;

    let server = TestServer::start("VideoPipeline").await;
    let (mut alice, mut bob) = connect_pair(&server, capabilities_to_proto(&caps)).await;
    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);

    // Alice joins mic-muted to prove paired screen/game audio is unaffected by mic mute.
    let _ = alice
        .join_voice(&voice_channel.id, true, false)
        .await
        .unwrap();
    let _ = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    let width = 320u32;
    let height = 180u32;
    let encoder = open_encoder(
        VideoEncoderConfig {
            codec,
            width,
            height,
            fps_num: 60,
            bitrate_kbps: 2_500,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        },
        None,
    )
    .unwrap();
    let actual_codec = encoder.codec();

    let stream_info = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamScreen as i32,
            codec: proto_codec_from_video(actual_codec) as i32,
            width,
            height,
            fps_num: 60,
            chroma_444: false,
            with_audio: true,
        })
        .await
        .unwrap();
    assert!(stream_info.video_track_id > 0);
    assert!(stream_info.audio_track_id > 0);

    // Prepare synthetic screen capture slot + synthetic 48 kHz stereo game audio ring buffer.
    let capture_slot = LatestCaptureSlot::new();
    let capture_stream = ScreenCaptureStream::from_slot(
        CaptureSessionInfo {
            width,
            height,
            source_label: "Synthetic Game".into(),
            process_id: None,
            restore_token: None,
        },
        capture_slot.clone(),
        Box::new(NoopCaptureStop),
    );

    let (mut audio_prod, audio_cons) = rtrb::RingBuffer::<f32>::new(480 * 2 * 32);
    let audio_capture = CaptureStream::new(
        audio_cons,
        2,
        Arc::new(StreamTelemetry::default()),
        Box::new(NoopAudioStop),
    );

    let publisher = VideoPublishEngine::start(
        capture_stream,
        encoder,
        VideoPublishStartParams {
            video_track_id: stream_info.video_track_id,
            kind: VideoStreamKind::VideoStreamScreen,
            width,
            height,
            max_width: width,
            max_height: height,
            fps_num: 60,
            bitrate_kbps: 2_500,
            chroma_444: false,
            video_transport: alice.video_transport(),
            attached_audio: Some(AttachedStreamAudio {
                capture: audio_capture,
                audio_track_id: stream_info.audio_track_id,
                bitrate_kbps: 256,
                transport: alice.datagram_transport(),
            }),
        },
    )
    .unwrap();

    // 1. Alice renders 2 frames BEFORE Bob subscribes, then freezes (static desktop scenario).
    capture_slot.push(synthetic_bgra_frame(width, height, 0));
    sleep(Duration::from_millis(25)).await;
    capture_slot.push(synthetic_bgra_frame(width, height, 1));
    sleep(Duration::from_millis(40)).await;
    // The first frame takes longer on a busy machine.
    let deadline = Instant::now() + Duration::from_secs(2);
    while publisher.control().telemetry_snapshot().frames_sent == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(5)).await;
    }
    assert!(
        publisher.control().telemetry_snapshot().frames_sent >= 1,
        "publisher should encode and send initial frames"
    );

    // 2. Bob opts in to watch Alice's stream (video + paired stereo audio) while screen is static.
    let (pli_tx, _pli_rx) = mpsc::unbounded_channel::<u32>();
    let mut viewer_mgr = VideoViewerManager::new(bob.video_transport(), pli_tx, true);
    let bob_slot = viewer_mgr.watch_track(stream_info.video_track_id).unwrap();

    let sub_info = bob
        .subscribe_video(stream_info.video_track_id, true)
        .await
        .unwrap();
    assert_eq!(sub_info.video_track_id, stream_info.video_track_id);

    // Server immediately pushes a PLI event to Alice; Alice forwards it to `VideoPublishControl`.
    let got_pli = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(ServerEvent::VoiceRoom(ev)) = alice.next_event().await
                && let Some(voice_room_event::Event::KeyframeRequestedTrackId(tid)) = ev.event
                && tid == stream_info.video_track_id
            {
                publisher.control().request_keyframe();
                return true;
            }
        }
    })
    .await
    .expect("Alice should receive SFU PLI when Bob subscribes");
    assert!(got_pli);

    // Even with NO new capture frames arriving, Alice's cached-frame PLI handler re-encodes
    // an IDR keyframe and Bob decodes a full 320x180 NV12 frame immediately!
    let deadline = Instant::now() + Duration::from_secs(3);
    while bob_slot.generation() == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(10)).await;
    }
    let first_decoded = bob_slot
        .latest()
        .expect("Bob should decode static screen immediately via PLI");
    assert_eq!(first_decoded.width, width);
    assert_eq!(first_decoded.height, height);
    assert_eq!(first_decoded.frame.format, PixelFormat::Nv12);

    // 3. Push moving video frames + 440 Hz stereo game audio frames and verify continuous flow.
    let gen_before_motion = bob_slot.generation();
    let mut sample_idx = 0usize;
    for frame_num in 2..8u32 {
        capture_slot.push(synthetic_bgra_frame(width, height, frame_num));
        // Push two 10 ms stereo PCM frames (960 frames * 2 channels) of 440 Hz sine wave.
        if let Ok(mut chunk) = audio_prod.write_chunk_uninit(960 * 2) {
            let (first, second) = chunk.as_mut_slices();
            for slot in first.iter_mut().chain(second.iter_mut()) {
                let t = (sample_idx / 2) as f32 / 48_000.0;
                let val = (TAU * 440.0 * t).sin() * 0.35;
                slot.write(val);
                sample_idx += 1;
            }
            // SAFETY: Every slot in `first` and `second` was written above.
            unsafe { chunk.commit_all() };
        }
        sleep(Duration::from_millis(25)).await;
    }

    let motion_deadline = Instant::now() + Duration::from_secs(3);
    while bob_slot.generation() < gen_before_motion + 3 && Instant::now() < motion_deadline {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(
        bob_slot.generation() >= gen_before_motion + 3,
        "Bob should continuously decode new frames (got gen {})",
        bob_slot.generation()
    );

    // 4. Verify Bob receives and mixes non-silent FLAG_SCREEN_AUDIO Opus datagrams despite Alice's mic mute.
    let bob_dgram = bob.datagram_transport();
    let mut mixer = AudioMixer::new(FrameDurationMode::Ms10, JitterBufferConfig::default());
    let mut screen_audio_packets = 0u32;
    let audio_deadline = Instant::now() + Duration::from_secs(2);
    while screen_audio_packets < 3 && Instant::now() < audio_deadline {
        if let Ok(Ok((hdr, payload))) =
            timeout(Duration::from_millis(200), bob_dgram.recv_audio_datagram()).await
            && hdr.track_id == stream_info.audio_track_id
        {
            assert!(
                hdr.flags.contains(AudioFlags::SCREEN_AUDIO),
                "screen audio packets must carry AudioFlags::SCREEN_AUDIO"
            );
            mixer.push_packet(hdr, payload).unwrap();
            screen_audio_packets += 1;
        }
    }
    assert!(
        screen_audio_packets >= 3,
        "Bob should receive paired stereo screen audio datagrams"
    );

    let mut mix_buf = vec![0.0f32; mixer.expected_stereo_pcm_len()];
    let mut peak_rms = 0.0f32;
    for _ in 0..5 {
        mixer.mix_frame(&mut mix_buf).unwrap();
        let rms = (mix_buf.iter().map(|s| s * s).sum::<f32>() / mix_buf.len() as f32).sqrt();
        peak_rms = peak_rms.max(rms);
    }
    assert!(
        peak_rms > 0.05,
        "decoded paired screen audio should contain audible 440 Hz tone (peak RMS {peak_rms:.4})"
    );

    // 5. Verify live telemetry on both publisher and viewer.
    let pub_stats = publisher.control().telemetry_snapshot();
    assert!(pub_stats.frames_sent >= 4);
    assert!(pub_stats.keyframes_sent >= 2);
    assert!(pub_stats.audio_packets_sent >= 3);

    let viewer_stats = viewer_mgr.telemetry_snapshot();
    let bob_track_stats = viewer_stats
        .get(&stream_info.video_track_id)
        .expect("viewer telemetry should include watched track");
    assert!(bob_track_stats.frames_decoded >= 4);
    assert!(bob_track_stats.bytes_received > 0);
    assert!(bob_track_stats.keyframes_received >= 1);
    assert!(bob_track_stats.largest_frame_bytes > 0);
    assert!(bob_track_stats.decode_ms > 0.0);
    assert!(
        bob_track_stats.frames_shown >= 1,
        "the test read the slot, so a frame counts as shown"
    );
    assert_eq!(bob_track_stats.width, width);
    assert_eq!(bob_track_stats.height, height);

    // 6. The captured window closes: the publisher reports it, though its audio could go on.
    assert!(!publisher.has_ended());
    capture_slot.close();
    let ended_deadline = Instant::now() + Duration::from_secs(2);
    while !publisher.has_ended() && Instant::now() < ended_deadline {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(publisher.has_ended(), "a closed capture ends the stream");

    // 7. Clean teardown.
    viewer_mgr.unwatch_track(stream_info.video_track_id);
    viewer_mgr.stop();
    bob.unsubscribe_video(stream_info.video_track_id)
        .await
        .unwrap();
    publisher.stop();
    alice
        .stop_video_stream(stream_info.video_track_id)
        .await
        .unwrap();

    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn end_to_end_webcam_yuyv_publish_and_screen_coexistence() {
    let caps = probe_capabilities();
    let Some(probed_enc) = caps.encoders.first() else {
        return;
    };
    let codec = probed_enc.codec;

    let server = TestServer::start("WebcamPipeline").await;
    let (mut alice, mut bob) = connect_pair(&server, capabilities_to_proto(&caps)).await;
    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);

    let _ = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let _ = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    let width = 320u32;
    let height = 180u32;

    // Publish a screen share first, then a webcam simultaneously from the same user.
    let screen_info = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamScreen as i32,
            codec: proto_codec_from_video(codec) as i32,
            width,
            height,
            fps_num: 30,
            chroma_444: false,
            with_audio: false,
        })
        .await
        .unwrap();

    let webcam_enc = open_encoder(
        VideoEncoderConfig {
            codec,
            width,
            height,
            fps_num: 30,
            bitrate_kbps: 1_500,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        },
        None,
    )
    .unwrap();
    let webcam_codec = webcam_enc.codec();

    let webcam_info = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamWebcam as i32,
            codec: proto_codec_from_video(webcam_codec) as i32,
            width,
            height,
            fps_num: 30,
            chroma_444: false,
            with_audio: false,
        })
        .await
        .unwrap();
    assert_ne!(screen_info.video_track_id, webcam_info.video_track_id);
    assert_eq!(webcam_info.kind(), VideoStreamKind::VideoStreamWebcam);
    assert_eq!(webcam_info.audio_track_id, 0);

    let cam_slot = LatestCaptureSlot::new();
    let cam_stream = VideoCaptureStream::from_slot(
        CaptureSessionInfo {
            width,
            height,
            source_label: "Synthetic Webcam".into(),
            process_id: None,
            restore_token: None,
        },
        cam_slot.clone(),
        Box::new(NoopCaptureStop),
    );

    let cam_pub = VideoPublishEngine::start(
        cam_stream,
        webcam_enc,
        VideoPublishStartParams {
            video_track_id: webcam_info.video_track_id,
            kind: VideoStreamKind::VideoStreamWebcam,
            width,
            height,
            max_width: width,
            max_height: height,
            fps_num: 30,
            bitrate_kbps: 1_500,
            chroma_444: false,
            video_transport: alice.video_transport(),
            attached_audio: None,
        },
    )
    .unwrap();

    // Subscribe Bob directly to inspect the raw GOP header flags for FLAG_WEBCAM.
    let sub = bob
        .subscribe_video(webcam_info.video_track_id, false)
        .await
        .unwrap();
    assert_eq!(sub.kind(), VideoStreamKind::VideoStreamWebcam);

    // Feed YUYV frames (typical raw webcam output).
    for i in 0..4u32 {
        let mut frame = VideoFrame::new_yuyv(width, height, u64::from(i) * 33_333);
        frame.planes[0][0] = 80 + (i as u8) * 10;
        cam_slot.push(frame);
        sleep(Duration::from_millis(40)).await;
    }

    let bob_video = bob.video_transport();
    let gop = timeout(Duration::from_secs(3), bob_video.accept_gop_stream())
        .await
        .expect("Bob should receive webcam GOP stream")
        .unwrap();
    assert_eq!(gop.header().track_id, webcam_info.video_track_id);
    assert!(
        gop.header().flags.contains(VideoGopFlags::WEBCAM),
        "webcam GOP header must set VideoGopFlags::WEBCAM"
    );
    assert!(
        !gop.header().flags.contains(VideoGopFlags::SCREEN_SHARE),
        "webcam GOP header must not set VideoGopFlags::SCREEN_SHARE"
    );

    cam_pub.stop();
    alice
        .stop_video_stream(webcam_info.video_track_id)
        .await
        .unwrap();
    alice
        .stop_video_stream(screen_info.video_track_id)
        .await
        .unwrap();
    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}

/// The SFU resets a viewer's GOP stream once a newer GOP supersedes it, and that reset can reach
/// the viewer before the newer stream's header. It isn't a lost stream: asking for a keyframe
/// would make the sender encode a needless one, starting another GOP that can race the same way.
#[tokio::test]
async fn superseded_gop_resets_do_not_request_keyframes() {
    let caps = probe_capabilities();
    let Some(probed_enc) = caps.encoders.first() else {
        // This machine has no working encoders; skip gracefully.
        return;
    };

    let server = TestServer::start("SupersededGop").await;
    let (mut alice, mut bob) = connect_pair(&server, capabilities_to_proto(&caps)).await;
    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);
    let _ = alice
        .join_voice(&voice_channel.id, true, false)
        .await
        .unwrap();
    let _ = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    let (width, height) = (320u32, 180u32);
    let mut encoder = open_encoder(
        VideoEncoderConfig {
            codec: probed_enc.codec,
            width,
            height,
            fps_num: 60,
            bitrate_kbps: 2_500,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        },
        None,
    )
    .unwrap();
    let codec = encoder.codec();

    // Two GOPs of two frames each.
    let mut packets = Vec::new();
    for i in 0..4u32 {
        if i == 2 {
            encoder.request_keyframe();
        }
        encoder
            .encode(&synthetic_bgra_frame(width, height, i), &mut packets)
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while packets.len() < 4 && Instant::now() < deadline {
        encoder.poll(&mut packets).unwrap();
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(packets.len(), 4, "encoder should emit all four frames");
    assert!(packets[0].is_keyframe && packets[2].is_keyframe);

    let stream_info = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamScreen as i32,
            codec: proto_codec_from_video(codec) as i32,
            width,
            height,
            fps_num: 60,
            chroma_444: false,
            with_audio: false,
        })
        .await
        .unwrap();
    let track_id = stream_info.video_track_id;

    let (pli_tx, mut pli_rx) = mpsc::unbounded_channel::<u32>();
    let mut viewer = VideoViewerManager::new(bob.video_transport(), pli_tx, false);
    viewer.watch_track(track_id).unwrap();
    bob.subscribe_video(track_id, false).await.unwrap();

    let decoded_at_least = |viewer: &VideoViewerManager, n: u64| {
        viewer
            .telemetry_snapshot()
            .get(&track_id)
            .is_some_and(|t| t.frames_decoded >= n)
    };
    let video = alice.video_transport();
    let gop_header = |gop_id| VideoGopHeader {
        codec,
        layer_id: 0,
        flags: VideoGopFlags::SCREEN_SHARE,
        track_id,
        gop_id,
        width: width as u16,
        height: height as u16,
        fps_num: 60,
    };
    let frame_header = |frame_idx, pkt: &entmoot_video::EncodedVideoPacket| VideoFrameHeader {
        frame_idx,
        flags: if pkt.is_keyframe {
            VideoFrameFlags::KEYFRAME
        } else {
            VideoFrameFlags::EMPTY
        },
        pts_us: pkt.pts_us,
        payload_len: pkt.data.len() as u32,
    };

    let mut gop1 = video.open_gop_stream(gop_header(1)).await.unwrap();
    for (idx, pkt) in packets[..2].iter().enumerate() {
        gop1.send_frame(frame_header(idx as u16, pkt), &pkt.data)
            .await
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while !decoded_at_least(&viewer, 2) && Instant::now() < deadline {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(decoded_at_least(&viewer, 2), "Bob should decode GOP 1");

    // GOP 2 starts before GOP 1 is finished, as when the sender's FIN waits behind the new
    // keyframe: the SFU resets Bob's GOP 1 stream.
    let mut gop2 = video.open_gop_stream(gop_header(2)).await.unwrap();
    for (idx, pkt) in packets[2..].iter().enumerate() {
        gop2.send_frame(frame_header(idx as u16, pkt), &pkt.data)
            .await
            .unwrap();
    }
    gop2.finish();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !decoded_at_least(&viewer, 4) && Instant::now() < deadline {
        sleep(Duration::from_millis(10)).await;
    }
    assert!(decoded_at_least(&viewer, 4), "Bob should decode GOP 2");

    // Long enough for any recovery request to go out.
    sleep(Duration::from_millis(600)).await;
    let stats = viewer.telemetry_snapshot()[&track_id].clone();
    assert_eq!(stats.frames_dropped, 0);
    assert_eq!(
        stats.recovery_requests, 0,
        "a superseded GOP's reset must not request a keyframe"
    );
    assert!(pli_rx.try_recv().is_err());
    drop(gop1);
    viewer.stop();
}
