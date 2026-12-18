//! Integration tests for multiplexing a dedicated `entmoot-bulk/1` QUIC connection on the same
//! UDP port for video GOP streams and blob transfers, isolated from the primary voice/control
//! connection.

mod common;

use std::io::Cursor;
use std::time::Duration;

use bytes::Bytes;
use entmoot_net::framing::{read_proto, write_proto};
use entmoot_net::tls::TlsTrustMode;
use entmoot_net::transport::{build_bulk_client_config, create_client_endpoint};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::media::{
    AudioCodecId, AudioFlags, AudioPacketHeader, VideoCodecId, VideoFrameFlags, VideoFrameHeader,
    VideoGopFlags, VideoGopHeader,
};
use entmoot_proto::wire::{
    BulkAttachRequest, BulkAttachResponse, ChannelKind, StartVideoStreamRequest, VideoCodec,
    VideoStreamKind,
};

use common::{TestServer, first_channel};

#[tokio::test]
async fn bulk_connection_isolates_blobs_and_video_and_rejects_bad_tokens() {
    let server = TestServer::start("BulkConnection").await;
    let mut alice = server.connect_owner("Alice").await;
    let mut bob = server.connect_member(&mut alice, "Bob").await;

    assert!(alice.has_bulk_connection());
    assert!(bob.has_bulk_connection());
    assert!(alice.bulk_path_telemetry().is_some());

    // 1. Blob upload + download traffic goes over the bulk connection, not primary.
    let primary_tx_before_blob = alice.path_telemetry().tx_bytes;
    let bulk_tx_before_blob = alice.bulk_path_telemetry().unwrap().tx_bytes;

    let payload = vec![0x5Au8; 1024 * 1024];
    let hash = BlobHash::from_bytes(*blake3::hash(&payload).as_bytes());
    alice
        .blob_transport()
        .upload(
            hash,
            payload.len() as u64,
            Cursor::new(payload.clone()),
            |_| {},
        )
        .await
        .unwrap();

    let mut downloaded = Vec::with_capacity(payload.len());
    bob.blob_transport()
        .download(hash, &mut downloaded, |_| {})
        .await
        .unwrap();
    assert_eq!(downloaded, payload);

    let primary_tx_delta = alice.path_telemetry().tx_bytes - primary_tx_before_blob;
    let bulk_tx_delta = alice.bulk_path_telemetry().unwrap().tx_bytes - bulk_tx_before_blob;
    assert!(
        bulk_tx_delta > 900_000,
        "expected blob upload bytes on bulk connection, got {bulk_tx_delta}"
    );
    assert!(
        primary_tx_delta < 16_384,
        "primary connection sent too many bytes during blob upload: {primary_tx_delta}"
    );

    // 2. Voice datagrams + RPC ping use primary while video GOP streams use bulk.
    let channels = alice.list_channels().await.unwrap();
    let lounge = first_channel(&channels, ChannelKind::ChannelVoice);
    let alice_join = alice.join_voice(&lounge.id, false, false).await.unwrap();
    let _bob_join = bob.join_voice(&lounge.id, false, false).await.unwrap();

    let stream = alice
        .start_video_stream(StartVideoStreamRequest {
            kind: VideoStreamKind::VideoStreamScreen as i32,
            codec: VideoCodec::Av1 as i32,
            width: 1920,
            height: 1080,
            fps_num: 60,
            chroma_444: false,
            with_audio: false,
        })
        .await
        .unwrap();
    bob.subscribe_video(stream.video_track_id, false)
        .await
        .unwrap();

    let primary_tx_before_video = alice.path_telemetry().tx_bytes;
    let bulk_tx_before_video = alice.bulk_path_telemetry().unwrap().tx_bytes;
    let bulk_rx_bob_before = bob.bulk_path_telemetry().unwrap().rx_bytes;

    let mut sender = alice
        .video_transport()
        .open_gop_stream(VideoGopHeader {
            codec: VideoCodecId::Av1,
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
    let video_frame = vec![0xABu8; 64 * 1024];
    sender
        .send_frame(
            VideoFrameHeader {
                frame_idx: 0,
                flags: VideoFrameFlags::KEYFRAME,
                pts_us: 1000,
                payload_len: video_frame.len() as u32,
            },
            &video_frame,
        )
        .await
        .unwrap();
    sender.finish();

    let mut receiver = bob.video_transport().accept_gop_stream().await.unwrap();
    let (_fhdr, got_video) = receiver.recv_frame().await.unwrap().unwrap();
    assert_eq!(got_video.len(), video_frame.len());

    // Voice datagrams still travel on the primary connection.
    let audio_hdr = AudioPacketHeader {
        flags: AudioFlags::STEREO | AudioFlags::SPEECH,
        codec: AudioCodecId::Opus,
        track_id: alice_join.assigned_voice_track_id,
        seq: 1,
        timestamp_us: 20_000,
    };
    alice.send_audio_datagram(audio_hdr, b"opus-pkt").unwrap();
    let (got_hdr, got_audio) =
        tokio::time::timeout(Duration::from_secs(2), bob.recv_audio_datagram())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(got_hdr.track_id, alice_join.assigned_voice_track_id);
    assert_eq!(got_audio, Bytes::from_static(b"opus-pkt"));
    let _rtt = alice.ping().await.unwrap();

    let video_bulk_delta = alice.bulk_path_telemetry().unwrap().tx_bytes - bulk_tx_before_video;
    let video_primary_delta = alice.path_telemetry().tx_bytes - primary_tx_before_video;
    let bob_bulk_rx_delta = bob.bulk_path_telemetry().unwrap().rx_bytes - bulk_rx_bob_before;
    assert!(
        video_bulk_delta > 60_000 && bob_bulk_rx_delta > 60_000,
        "expected video GOP bytes on bulk connections (tx={video_bulk_delta}, rx={bob_bulk_rx_delta})"
    );
    assert!(
        video_primary_delta < 16_384,
        "primary connection carried unexpected video volume ({video_primary_delta} bytes)"
    );

    // 3. Unknown token on `entmoot-bulk/1` is rejected with `ok: false`.
    let rogue_ep = create_client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
    let rogue_cfg = build_bulk_client_config(TlsTrustMode::Pinned(server.fingerprint())).unwrap();
    let rogue_addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        server.port(),
    );
    let rogue_conn = rogue_ep
        .connect_with(rogue_cfg, rogue_addr, "127.0.0.1")
        .unwrap()
        .await
        .unwrap();
    let (mut b_send, mut b_recv) = rogue_conn.open_bi().await.unwrap();
    write_proto(
        &mut b_send,
        &BulkAttachRequest {
            token: vec![0x42u8; 32],
        },
    )
    .await
    .unwrap();
    let _ = b_send.finish();
    let resp: BulkAttachResponse = read_proto(&mut b_recv).await.unwrap();
    assert!(!resp.ok, "invalid bulk token must be rejected");
    rogue_conn.close(0u32.into(), b"done");
    rogue_ep.wait_idle().await;

    // 4. Closing clients finishes promptly (`endpoint.wait_idle()` closes both connections).
    tokio::time::timeout(Duration::from_secs(3), alice.close())
        .await
        .expect("alice.close() should finish without hanging on bulk connection");
    tokio::time::timeout(Duration::from_secs(3), bob.close())
        .await
        .expect("bob.close() should finish without hanging on bulk connection");
    server.shutdown().await;
}
