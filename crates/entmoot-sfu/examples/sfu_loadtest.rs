//! Load test for the SFU's routing: simulated voice rooms where some peers talk, some share their
//! screen, and everybody else listens and watches.
//!
//! Run with: `cargo run --release -p entmoot-sfu --example sfu_loadtest`
//! (`-- --help` lists the options). The default load sends viewers about 1.6 Gbit/s.
//!
//! Peers live in this process and talk to [`SfuRegistry`] directly, so this measures routing,
//! locking and queueing, not QUIC encryption or the network. Payloads are never copied, as on the
//! server. `--flood` sends video as fast as the viewers take it, to find the routing limit.
//!
//! Fails if a packet goes missing without being reported as dropped, or if a viewer gets frames a
//! decoder couldn't use.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use clap::Parser;
use entmoot_proto::media::{
    AudioCodecId, AudioFlags, AudioPacketHeader, VideoCodecId, VideoFrameFlags, VideoFrameHeader,
    VideoGopFlags, VideoGopHeader,
};
use entmoot_proto::wire::{VideoCodec, VideoStreamKind, VoiceRoomEvent, voice_room_event};
use entmoot_sfu::{
    DatagramSendError, DatagramSink, EgressBudget, ForwardStats, JoinVoicePeer, SfuRegistry,
    StartVideoStreamParams, ViewerVideoMessage,
};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::interval_at;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Audio carried by one Opus packet, as the client sends it.
const AUDIO_PACKET_INTERVAL: Duration = Duration::from_millis(10);
/// The client's default voice bitrate.
const VOICE_KBPS: u32 = 192;
/// The client's default bitrate for a stream's audio.
const STREAM_AUDIO_KBPS: u32 = 256;
/// The client's default keyframe interval.
const GOP_SECS: u16 = 2;
/// Size of a keyframe relative to the other frames.
const KEYFRAME_WEIGHT: usize = 8;
/// Queue sizes the server gives each session.
const EVENT_QUEUE: usize = 256;
const VIDEO_QUEUE: usize = 128;
/// How far behind schedule a sender may fall before it gives up.
const MAX_LAG: Duration = Duration::from_millis(500);

/// Simulates voice rooms with screen shares and measures how the SFU routes them.
#[derive(Debug, Parser)]
struct Args {
    /// Voice rooms.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..))]
    rooms: u32,
    /// Peers in each room. Everyone watches and hears everyone else.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(2..))]
    peers: u32,
    /// Peers in each room who talk all the time.
    #[arg(long, default_value_t = 3)]
    speakers: u32,
    /// Peers in each room who share their screen, with audio.
    #[arg(long, default_value_t = 2)]
    streams: u32,
    /// Bitrate of each screen share in kbps.
    #[arg(long, default_value_t = 22_000, value_parser = clap::value_parser!(u32).range(200..=150_000))]
    video_kbps: u32,
    /// Framerate of each screen share.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(10..=240))]
    fps: u16,
    /// Length of the test in seconds.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
    seconds: u64,
    /// The server's `max_egress_mbps` (0 = unlimited).
    #[arg(long, default_value_t = 0)]
    egress_mbps: u32,
    /// Send video as fast as the viewers take it instead of at `--fps`. Audio keeps its pace.
    #[arg(long)]
    flood: bool,
}

/// Durations in buckets at most 1/8 wide relative to their value.
#[derive(Clone)]
struct Histogram {
    buckets: Vec<u64>,
    count: u64,
    max_ns: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            buckets: vec![0; Self::bucket(Self::LIMIT_NS) + 1],
            count: 0,
            max_ns: 0,
        }
    }
}

impl Histogram {
    /// About 18 minutes. Longer durations share the last bucket.
    const LIMIT_NS: u64 = 1 << 40;

    /// Durations under 16 ns have a bucket each; from there every power of two has eight.
    fn bucket(ns: u64) -> usize {
        let shift = (ns | 8).ilog2() - 3;
        shift as usize * 8 + (ns >> shift) as usize
    }

    /// The longest duration counted in `bucket`.
    fn bucket_end_ns(bucket: usize) -> u64 {
        let shift = (bucket / 8).saturating_sub(1);
        (((bucket - shift * 8) as u64 + 1) << shift) - 1
    }

    fn record(&mut self, ns: u64) {
        self.buckets[Self::bucket(ns.min(Self::LIMIT_NS))] += 1;
        self.count += 1;
        self.max_ns = self.max_ns.max(ns);
    }

    fn merge(&mut self, other: &Self) {
        for (bucket, n) in self.buckets.iter_mut().zip(&other.buckets) {
            *bucket += n;
        }
        self.count += other.count;
        self.max_ns = self.max_ns.max(other.max_ns);
    }

    /// The duration in µs that a share `p` (0 to 1) of the recorded ones don't exceed.
    fn percentile_us(&self, p: f64) -> f64 {
        let rank = (self.count as f64 * p).ceil() as u64;
        let mut seen = 0;
        for (bucket, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Self::bucket_end_ns(bucket).min(self.max_ns) as f64 / 1e3;
            }
        }
        self.max_us()
    }

    fn max_us(&self) -> f64 {
        self.max_ns as f64 / 1e3
    }
}

/// Send times in nanoseconds since the test began. They travel in the packets' timestamp fields,
/// which the SFU never reads.
#[derive(Clone, Copy)]
struct Clock(Instant);

impl Clock {
    fn now_ns(self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
}

/// What senders handed to the SFU and what it reported back. Video counts frames only, not the
/// messages that start and end a GOP.
#[derive(Default)]
struct Sent {
    /// Packets due during the test. With `--flood`, as many as were sent.
    planned: u64,
    packets: u64,
    delivered: u64,
    dropped: u64,
    rejected: u64,
    /// Time each forwarding call took, waits included.
    calls: Histogram,
}

impl Sent {
    fn record(&mut self, stats: ForwardStats, call: Duration) {
        self.packets += 1;
        self.delivered += stats.delivered as u64;
        self.dropped += stats.dropped as u64;
        self.rejected += u64::from(stats.rejected);
        self.calls.record(call.as_nanos() as u64);
    }

    fn merge(&mut self, other: &Self) {
        self.planned += other.planned;
        self.packets += other.packets;
        self.delivered += other.delivered;
        self.dropped += other.dropped;
        self.rejected += other.rejected;
        self.calls.merge(&other.calls);
    }
}

/// What reached the receiving peers.
#[derive(Default)]
struct Received {
    packets: u64,
    bytes: u64,
    /// Video frames that didn't follow the previous frame of their GOP.
    undecodable: u64,
    /// Time from just before the SFU got a packet until its receiver had it.
    latency: Histogram,
}

impl Received {
    fn record(&mut self, bytes: usize, latency_ns: u64) {
        self.packets += 1;
        self.bytes += bytes as u64;
        self.latency.record(latency_ns);
    }

    fn merge(&mut self, other: &Self) {
        self.packets += other.packets;
        self.bytes += other.bytes;
        self.undecodable += other.undecodable;
        self.latency.merge(&other.latency);
    }
}

/// Receives a peer's audio. Senders share a lock, as they do on a QUIC connection.
struct AudioReceiver {
    clock: Clock,
    received: Mutex<Received>,
}

impl DatagramSink for AudioReceiver {
    fn send_datagram(&self, payload: Bytes) -> Result<(), DatagramSendError> {
        let Ok(header) = AudioPacketHeader::decode(&mut payload.as_ref()) else {
            return Err(DatagramSendError::Closed);
        };
        let latency_ns = self.clock.now_ns().saturating_sub(header.timestamp_us);
        self.received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(payload.len(), latency_ns);
        Ok(())
    }
}

/// Receives a peer's video until the SFU drops the sending half.
async fn receive_video(clock: Clock, mut video_rx: mpsc::Receiver<ViewerVideoMessage>) -> Received {
    let mut received = Received::default();
    // The GOP and frame index each track continues with.
    let mut expected: HashMap<u32, (u32, u16)> = HashMap::new();
    while let Some(message) = video_rx.recv().await {
        match message {
            ViewerVideoMessage::StartGop { header, .. } => {
                expected.insert(header.track_id, (header.gop_id, 0));
            }
            ViewerVideoMessage::Frame {
                track_id,
                gop_id,
                raw_frame_header,
                payload,
            } => {
                let Ok(header) = VideoFrameHeader::decode(&mut raw_frame_header.as_ref()) else {
                    received.undecodable += 1;
                    continue;
                };
                let latency_ns = clock.now_ns().saturating_sub(header.pts_us);
                received.record(raw_frame_header.len() + payload.len(), latency_ns);
                match expected.get_mut(&track_id) {
                    Some(next) if *next == (gop_id, header.frame_idx) => next.1 += 1,
                    _ => received.undecodable += 1,
                }
            }
            ViewerVideoMessage::EndGop { .. } | ViewerVideoMessage::TrackEnded { .. } => {}
        }
    }
    received
}

/// Takes a peer's room events so its queue never fills, and notes keyframe requests.
async fn receive_events(
    mut events_rx: mpsc::Receiver<VoiceRoomEvent>,
    keyframe_requested: Arc<AtomicBool>,
) {
    while let Some(event) = events_rx.recv().await {
        if let Some(voice_room_event::Event::KeyframeRequestedTrackId(_)) = event.event {
            keyframe_requested.store(true, Ordering::Relaxed);
        }
    }
}

/// One peer in a voice room.
struct Peer {
    user_id: String,
    connection_id: u64,
    voice_track_id: u32,
    /// Set when a viewer of this peer's stream needs a keyframe.
    keyframe_requested: Arc<AtomicBool>,
    video_tx: mpsc::Sender<ViewerVideoMessage>,
}

/// Sends one track's packets into the SFU while the test runs.
struct Sender {
    sfu: Arc<SfuRegistry>,
    clock: Clock,
    user_id: String,
    connection_id: u64,
    track_id: u32,
    /// When the first packet is due.
    first: Instant,
    /// Packets due from here on aren't sent.
    end: Instant,
}

impl Sender {
    /// Packets due at `interval` from `first` until `end`.
    fn planned(&self, interval: Duration) -> u64 {
        let time = self.end.saturating_duration_since(self.first);
        time.as_nanos().div_ceil(interval.as_nanos()) as u64
    }

    async fn send_audio(self, flags: AudioFlags, kbps: u32) -> Sent {
        let body = vec![0; kbps as usize * AUDIO_PACKET_INTERVAL.as_millis() as usize / 8];
        let mut sent = Sent {
            planned: self.planned(AUDIO_PACKET_INTERVAL),
            ..Sent::default()
        };
        let mut ticker = interval_at(self.first.into(), AUDIO_PACKET_INTERVAL);
        for seq in 0..sent.planned {
            ticker.tick().await;
            if Instant::now() > self.end + MAX_LAG {
                break;
            }
            let mut packet = BytesMut::with_capacity(AudioPacketHeader::ENCODED_LEN + body.len());
            AudioPacketHeader {
                flags,
                codec: AudioCodecId::Opus,
                track_id: self.track_id,
                seq: seq as u32,
                timestamp_us: self.clock.now_ns(),
            }
            .encode(&mut packet);
            packet.extend_from_slice(&body);

            let called = Instant::now();
            let stats = self
                .sfu
                .forward_audio_datagram(&self.user_id, self.connection_id, packet.freeze())
                .await;
            sent.record(stats, called.elapsed());
        }
        sent
    }

    /// Sends GOPs of [`GOP_SECS`], cut short when a viewer asks for a keyframe. With
    /// `flood_viewers`, frames go out as soon as all of those have room for them.
    async fn send_video(
        self,
        fps: u16,
        kbps: u32,
        keyframe_requested: Arc<AtomicBool>,
        flood_viewers: Option<Vec<mpsc::Sender<ViewerVideoMessage>>>,
    ) -> Sent {
        let gop_frames = fps * GOP_SECS;
        let gop_bytes = kbps as usize * 1_000 / 8 * GOP_SECS as usize;
        let frame_bytes = gop_bytes / (gop_frames as usize - 1 + KEYFRAME_WEIGHT);
        let keyframe = Bytes::from(vec![0; frame_bytes * KEYFRAME_WEIGHT]);
        let other_frame = keyframe.slice(..frame_bytes);

        let interval = Duration::from_secs(1) / u32::from(fps);
        let planned = self.planned(interval);
        let mut ticker = interval_at(self.first.into(), interval);
        let mut sent = Sent::default();
        let mut gop_id = 0;
        let mut frame_idx = 0;
        loop {
            if let Some(viewers) = &flood_viewers {
                while viewers.iter().any(|tx| tx.capacity() < VIDEO_QUEUE / 2) {
                    tokio::task::yield_now().await;
                }
                if Instant::now() > self.end {
                    break;
                }
            } else {
                if sent.packets == planned {
                    break;
                }
                ticker.tick().await;
                if Instant::now() > self.end + MAX_LAG {
                    break;
                }
            }

            let keyframe_requested = keyframe_requested.swap(false, Ordering::Relaxed);
            if gop_id == 0 || frame_idx == gop_frames || keyframe_requested {
                if gop_id != 0 {
                    self.end_gop(gop_id, &mut sent).await;
                }
                gop_id += 1;
                frame_idx = 0;
                self.start_gop(gop_id, fps, &mut sent).await;
            }
            let (flags, payload) = if frame_idx == 0 {
                (VideoFrameFlags::KEYFRAME, &keyframe)
            } else {
                (VideoFrameFlags::EMPTY, &other_frame)
            };
            let mut raw_header = BytesMut::with_capacity(VideoFrameHeader::ENCODED_LEN);
            VideoFrameHeader {
                frame_idx,
                flags,
                pts_us: self.clock.now_ns(),
                payload_len: payload.len() as u32,
            }
            .encode(&mut raw_header);

            let called = Instant::now();
            let stats = self
                .sfu
                .forward_video_frame(
                    &self.user_id,
                    self.connection_id,
                    self.track_id,
                    gop_id,
                    raw_header.freeze(),
                    payload.clone(),
                )
                .await;
            sent.record(stats, called.elapsed());
            frame_idx += 1;
        }
        self.end_gop(gop_id, &mut sent).await;
        sent.planned = if flood_viewers.is_some() {
            sent.packets
        } else {
            planned
        };
        sent
    }

    async fn start_gop(&self, gop_id: u32, fps: u16, sent: &mut Sent) {
        let header = VideoGopHeader {
            codec: VideoCodecId::H264,
            layer_id: 0,
            flags: VideoGopFlags::SCREEN_SHARE,
            track_id: self.track_id,
            gop_id,
            width: 2560,
            height: 1440,
            fps_num: fps,
        };
        let mut raw_header = BytesMut::with_capacity(VideoGopHeader::ENCODED_LEN);
        header.encode(&mut raw_header);
        let stats = self
            .sfu
            .forward_video_gop_start(
                &self.user_id,
                self.connection_id,
                header,
                raw_header.freeze(),
            )
            .await;
        sent.rejected += u64::from(stats.rejected);
    }

    async fn end_gop(&self, gop_id: u32, sent: &mut Sent) {
        let stats = self
            .sfu
            .forward_video_gop_end(&self.user_id, self.connection_id, self.track_id, gop_id)
            .await;
        sent.rejected += u64::from(stats.rejected);
    }
}

/// Logs the results for one kind of media, if any was sent.
fn report(media: &str, sent: &Sent, received: &Received, elapsed: Duration) {
    if sent.packets == 0 {
        return;
    }
    let secs = elapsed.as_secs_f64();
    info!(
        media,
        sent = sent.packets,
        delivered = sent.delivered,
        dropped = sent.dropped,
        delivered_per_sec = (sent.delivered as f64 / secs) as u64,
        out_mbps = format_args!("{:.1}", received.bytes as f64 * 8.0 / 1e6 / secs),
        "throughput"
    );
    info!(
        media,
        p50_us = format_args!("{:.1}", received.latency.percentile_us(0.5)),
        p99_us = format_args!("{:.1}", received.latency.percentile_us(0.99)),
        max_us = format_args!("{:.1}", received.latency.max_us()),
        "latency from sender to receiver"
    );
    info!(
        media,
        p50_us = format_args!("{:.1}", sent.calls.percentile_us(0.5)),
        p99_us = format_args!("{:.1}", sent.calls.percentile_us(0.99)),
        max_us = format_args!("{:.1}", sent.calls.max_us()),
        "time per forwarding call"
    );
}

/// Checks that every packet sent to `receivers` peers was either received or reported as dropped.
fn check(media: &str, sent: &Sent, received: &Received, receivers: u32) -> Result<(), String> {
    let expected = sent.packets * u64::from(receivers);
    if sent.rejected != 0 {
        return Err(format!("the SFU rejected {} {media} calls", sent.rejected));
    }
    if sent.delivered + sent.dropped != expected {
        return Err(format!(
            "{media}: {expected} packets due at receivers, but {} reported delivered and {} dropped",
            sent.delivered, sent.dropped
        ));
    }
    if received.packets != sent.delivered {
        return Err(format!(
            "{media}: {} packets reported delivered, but {} received",
            sent.delivered, received.packets
        ));
    }
    if received.undecodable != 0 {
        return Err(format!(
            "{media}: {} frames arrived without the ones they build on",
            received.undecodable
        ));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    // The SFU logs every join and subscription at info.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("warn,sfu_loadtest=info")),
        )
        .init();
    if args.speakers > args.peers || args.streams > args.peers {
        return Err("--speakers and --streams can't exceed --peers".into());
    }
    if args.flood && args.streams == 0 {
        return Err("--flood needs at least one stream".into());
    }
    if cfg!(debug_assertions) {
        warn!("debug build: run with --release for meaningful numbers");
    }

    let clock = Clock(Instant::now());
    let sfu = SfuRegistry::with_egress_budget(Arc::new(EgressBudget::new(args.egress_mbps)));
    sfu.spawn_active_speaker_task();

    let mut audio_receivers = Vec::new();
    let mut video_receivers = JoinSet::new();
    let mut rooms = Vec::new();
    let mut connection_id = 0;
    for room in 0..args.rooms {
        let mut peers = Vec::new();
        for peer in 0..args.peers {
            connection_id += 1;
            let user_id = format!("room-{room}-peer-{peer}");
            let (events_tx, events_rx) = mpsc::channel(EVENT_QUEUE);
            let (video_tx, video_rx) = mpsc::channel(VIDEO_QUEUE);
            let keyframe_requested = Arc::new(AtomicBool::new(false));
            let audio_receiver = Arc::new(AudioReceiver {
                clock,
                received: Mutex::default(),
            });
            tokio::spawn(receive_events(events_rx, Arc::clone(&keyframe_requested)));
            video_receivers.spawn(receive_video(clock, video_rx));
            audio_receivers.push(Arc::clone(&audio_receiver));

            let joined = sfu
                .join_voice(
                    format!("room-{room}"),
                    JoinVoicePeer {
                        connection_id,
                        user_id: user_id.clone(),
                        display_name: user_id.clone(),
                        self_muted: false,
                        self_deafened: false,
                        capabilities: None,
                        sink: audio_receiver,
                        events_tx,
                        video_tx: video_tx.clone(),
                    },
                )
                .await;
            peers.push(Peer {
                user_id,
                connection_id,
                voice_track_id: joined.assigned_voice_track_id,
                keyframe_requested,
                video_tx,
            });
        }

        let mut streams = Vec::new();
        for publisher in &peers[..args.streams as usize] {
            let stream = sfu
                .start_video_stream(
                    &publisher.user_id,
                    publisher.connection_id,
                    StartVideoStreamParams {
                        kind: VideoStreamKind::VideoStreamScreen,
                        codec: VideoCodec::H264,
                        width: 2560,
                        height: 1440,
                        fps_num: u32::from(args.fps),
                        chroma_444: false,
                        with_audio: true,
                    },
                )
                .await?;
            for viewer in &peers {
                if viewer.connection_id != publisher.connection_id {
                    sfu.subscribe_video(
                        &viewer.user_id,
                        viewer.connection_id,
                        stream.video_track_id,
                        true,
                    )
                    .await?;
                }
            }
            streams.push(stream);
        }
        rooms.push((peers, streams));
    }

    info!(
        rooms = args.rooms,
        peers = args.peers,
        speakers = args.speakers,
        streams = args.streams,
        video_kbps = args.video_kbps,
        fps = args.fps,
        egress_mbps = args.egress_mbps,
        flood = args.flood,
        seconds = args.seconds,
        "load test running"
    );

    let start = Instant::now() + Duration::from_millis(100);
    let end = start + Duration::from_secs(args.seconds);
    let mut audio_senders = JoinSet::new();
    let mut video_senders = JoinSet::new();
    for (room, (peers, streams)) in (0..).zip(&rooms) {
        // Senders in a real call aren't in step, so spread the first packets over an interval.
        let sender =
            |peer: &Peer, index: u32, per_room: u32, track_id, interval: Duration| Sender {
                sfu: Arc::clone(&sfu),
                clock,
                user_id: peer.user_id.clone(),
                connection_id: peer.connection_id,
                track_id,
                first: start + interval * (room * per_room + index) / (args.rooms * per_room),
                end,
            };
        let audio_per_room = args.speakers + args.streams;
        for (index, peer) in (0..args.speakers).zip(peers) {
            let sender = sender(
                peer,
                index,
                audio_per_room,
                peer.voice_track_id,
                AUDIO_PACKET_INTERVAL,
            );
            let flags = AudioFlags::STEREO | AudioFlags::SPEECH;
            audio_senders.spawn(sender.send_audio(flags, VOICE_KBPS));
        }
        for (index, (peer, stream)) in (0..).zip(peers.iter().zip(streams)) {
            let audio = sender(
                peer,
                args.speakers + index,
                audio_per_room,
                stream.audio_track_id,
                AUDIO_PACKET_INTERVAL,
            );
            let flags = AudioFlags::STEREO | AudioFlags::SCREEN_AUDIO;
            audio_senders.spawn(audio.send_audio(flags, STREAM_AUDIO_KBPS));

            let frame_interval = Duration::from_secs(1) / u32::from(args.fps);
            let video = sender(
                peer,
                index,
                args.streams,
                stream.video_track_id,
                frame_interval,
            );
            let flood_viewers = args.flood.then(|| {
                peers
                    .iter()
                    .filter(|viewer| viewer.connection_id != peer.connection_id)
                    .map(|viewer| viewer.video_tx.clone())
                    .collect()
            });
            video_senders.spawn(video.send_video(
                args.fps,
                args.video_kbps,
                Arc::clone(&peer.keyframe_requested),
                flood_viewers,
            ));
        }
    }

    let mut audio_sent = Sent::default();
    while let Some(sent) = audio_senders.join_next().await {
        audio_sent.merge(&sent?);
    }
    let mut video_sent = Sent::default();
    while let Some(sent) = video_senders.join_next().await {
        video_sent.merge(&sent?);
    }
    let elapsed = start.elapsed();

    // Dropping every sending half ends the receivers once they have emptied their queues.
    drop(rooms);
    drop(sfu);
    let mut video_received = Received::default();
    while let Some(received) = video_receivers.join_next().await {
        video_received.merge(&received?);
    }
    let mut audio_received = Received::default();
    for receiver in &audio_receivers {
        let received = receiver.received.lock();
        audio_received.merge(&received.unwrap_or_else(PoisonError::into_inner));
    }

    report("audio", &audio_sent, &audio_received, elapsed);
    report("video", &video_sent, &video_received, elapsed);
    check("audio", &audio_sent, &audio_received, args.peers - 1)?;
    check("video", &video_sent, &video_received, args.peers - 1)?;

    let sent = audio_sent.packets + video_sent.packets;
    let planned = audio_sent.planned + video_sent.planned;
    let late = sent < planned;
    if late {
        warn!(
            sent,
            planned, "load not sustained: senders fell behind schedule"
        );
    }
    // Under an egress limit the SFU skips frames on purpose.
    let skipped = video_sent.dropped > 0 && args.egress_mbps == 0;
    if skipped {
        warn!(
            dropped = video_sent.dropped,
            "load not sustained: viewers fell behind and skipped frames"
        );
    }
    if !late && !skipped && !args.flood {
        info!("load sustained");
    }
    Ok(())
}
