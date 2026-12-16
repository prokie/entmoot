//! Video stream signaling, opt-in viewer subscriptions, PLI rate limiting, and zero-copy GOP
//! fanout.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use entmoot_proto::media::VideoGopHeader;
use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind, VoiceRoomEvent, voice_room_event};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::SfuRegistry;
use crate::egress::RateMeter;
use crate::room::{
    ActiveVideoStream, NO_DROPPED_GOP, NO_GOP_STARTED, VideoSubscriber, VoiceRoom, send_room_event,
    send_stream_viewers, send_track_ended, teardown_video_stream,
};
use crate::types::{ForwardStats, SfuError, StartVideoStreamParams, ViewerVideoMessage};

/// Minimum interval between forwarded PLI keyframe requests for the same video track.
pub(crate) const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);

impl SfuRegistry {
    /// Publishes a new screen-share or webcam video stream in the caller's active voice room,
    /// replacing any previous stream of the same [`entmoot_proto::wire::VideoStreamKind`] owned
    /// by the caller.
    pub async fn start_video_stream(
        &self,
        user_id: &str,
        connection_id: u64,
        params: StartVideoStreamParams,
    ) -> Result<VideoStreamInfo, SfuError> {
        if !(16..=7680).contains(&params.width) || !(16..=4320).contains(&params.height) {
            return Err(SfuError::InvalidParams(
                "width must be 16..=7680 and height must be 16..=4320",
            ));
        }
        if !(1..=240).contains(&params.fps_num) {
            return Err(SfuError::InvalidParams("fps_num must be 1..=240"));
        }

        let video_track_id = self.allocate_track_id();
        let audio_track_id = if params.with_audio {
            self.allocate_track_id()
        } else {
            0
        };

        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        let display_name = match room.peers.get(user_id) {
            Some(peer) if peer.connection_id == connection_id => peer.display_name.clone(),
            _ => return Err(SfuError::NotInVoice),
        };

        // Stop any existing stream of the same kind owned by this user before registering the new one.
        let replaced_tracks: Vec<u32> = room
            .streams
            .values()
            .filter(|s| s.info.owner_user_id == user_id && s.info.kind == params.kind as i32)
            .map(|s| s.info.video_track_id)
            .collect();
        for old_track_id in replaced_tracks {
            teardown_video_stream(room, &channel_id, old_track_id);
        }

        let info = VideoStreamInfo {
            owner_user_id: user_id.to_string(),
            owner_display_name: display_name,
            video_track_id,
            audio_track_id,
            kind: params.kind as i32,
            codec: params.codec as i32,
            width: params.width,
            height: params.height,
            fps_num: params.fps_num,
            chroma_444: params.chroma_444,
        };

        room.streams.insert(
            video_track_id,
            ActiveVideoStream {
                info: info.clone(),
                owner_connection_id: connection_id,
                subscribers: HashMap::new(),
                last_pli_ms: AtomicU64::new(0),
                latest_gop: AtomicU64::new(NO_GOP_STARTED),
                ingress: RateMeter::new(),
            },
        );
        if audio_track_id != 0 {
            room.screen_audio_tracks
                .insert(audio_track_id, video_track_id);
        }
        // Nobody watches yet; telling the owner so shows them a viewer count from the start.
        if let Some(stream) = room.streams.get(&video_track_id) {
            send_stream_viewers(&room.peers, &channel_id, stream);
        }

        let started_event = VoiceRoomEvent {
            channel_id: channel_id.clone(),
            event: Some(voice_room_event::Event::StreamStarted(info.clone())),
        };
        for other in room.peers.values() {
            if other.user_id != user_id {
                send_room_event(&other.events_tx, &other.user_id, started_event.clone());
            }
        }
        if params.kind == VideoStreamKind::VideoStreamScreen {
            self.publish_voice_channel(&inner.rooms, &channel_id);
        }

        info!(
            %user_id,
            %channel_id,
            video_track_id,
            audio_track_id,
            kind = ?params.kind,
            codec = ?params.codec,
            width = params.width,
            height = params.height,
            fps = params.fps_num,
            "started published video stream"
        );
        Ok(info)
    }

    /// Stops an active video stream owned by `(user_id, connection_id)` and notifies room peers
    /// and subscribed viewers.
    pub async fn stop_video_stream(
        &self,
        user_id: &str,
        connection_id: u64,
        video_track_id: u32,
    ) -> Result<(), SfuError> {
        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        if !room
            .peers
            .get(user_id)
            .is_some_and(|p| p.connection_id == connection_id)
        {
            return Err(SfuError::NotInVoice);
        }

        let was_screen = match room.streams.get(&video_track_id) {
            Some(stream)
                if stream.info.owner_user_id == user_id
                    && stream.owner_connection_id == connection_id =>
            {
                stream.info.kind == VideoStreamKind::VideoStreamScreen as i32
            }
            Some(_) => return Err(SfuError::NotStreamOwner),
            None => return Err(SfuError::StreamNotFound),
        };

        teardown_video_stream(room, &channel_id, video_track_id);
        if was_screen {
            self.publish_voice_channel(&inner.rooms, &channel_id);
        }
        info!(%user_id, %channel_id, video_track_id, "stopped published video stream");
        Ok(())
    }

    /// Subscribes a voice room member to an active video stream (opt-in viewing) and immediately
    /// triggers an IDR keyframe request (PLI) to the stream publisher.
    ///
    /// Subscribing again with a different `include_audio` only starts or stops the stream's
    /// audio. The video goes on as it was, without a new keyframe.
    pub async fn subscribe_video(
        &self,
        viewer_user_id: &str,
        viewer_connection_id: u64,
        video_track_id: u32,
        include_audio: bool,
    ) -> Result<VideoStreamInfo, SfuError> {
        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(viewer_user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        // Media the server sends now, for the egress limit check below.
        let egress_now = self
            .egress
            .is_limited()
            .then(|| self.projected_egress(&inner.rooms));
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        if !room
            .peers
            .get(viewer_user_id)
            .is_some_and(|p| p.connection_id == viewer_connection_id)
        {
            return Err(SfuError::NotInVoice);
        }

        let now_ms = self.now_ms();
        let (stream_info, owner_user_id, new_viewer) = {
            let stream = room
                .streams
                .get_mut(&video_track_id)
                .ok_or(SfuError::StreamNotFound)?;
            if let Some(sub) = stream.subscribers.get_mut(viewer_user_id)
                && sub.connection_id == viewer_connection_id
                && sub.include_audio != include_audio
            {
                sub.include_audio = include_audio;
                info!(
                    %viewer_user_id,
                    %channel_id,
                    video_track_id,
                    include_audio,
                    "viewer switched a video stream's audio"
                );
                return Ok(stream.info.clone());
            }
            if let (Some(limit), Some(egress_now)) = (self.egress.limit_bytes_per_sec(), egress_now)
                && !stream.subscribers.contains_key(viewer_user_id)
            {
                let stream_rate = stream.ingress.bytes_per_sec();
                if egress_now.saturating_add(stream_rate) > limit {
                    warn!(
                        %viewer_user_id,
                        %channel_id,
                        video_track_id,
                        egress_kbps = egress_now / 125,
                        stream_kbps = stream_rate / 125,
                        limit_kbps = limit / 125,
                        "refused video subscription over the egress limit"
                    );
                    return Err(SfuError::EgressLimitReached);
                }
            }
            let new_viewer = stream
                .subscribers
                .insert(
                    viewer_user_id.to_string(),
                    VideoSubscriber {
                        connection_id: viewer_connection_id,
                        include_audio,
                        dropped_gop: AtomicU64::new(NO_DROPPED_GOP),
                    },
                )
                .is_none();
            stream.last_pli_ms.store(now_ms, Ordering::Relaxed);
            (
                stream.info.clone(),
                stream.info.owner_user_id.clone(),
                new_viewer,
            )
        };

        // Immediately ask the publisher for a fresh IDR keyframe so the new viewer starts fast.
        if let Some(owner) = room.peers.get(&owner_user_id) {
            send_room_event(
                &owner.events_tx,
                &owner.user_id,
                VoiceRoomEvent {
                    channel_id: channel_id.clone(),
                    event: Some(voice_room_event::Event::KeyframeRequestedTrackId(
                        video_track_id,
                    )),
                },
            );
        }
        if new_viewer && let Some(stream) = room.streams.get(&video_track_id) {
            send_stream_viewers(&room.peers, &channel_id, stream);
        }

        info!(
            %viewer_user_id,
            %channel_id,
            video_track_id,
            include_audio,
            "peer subscribed to video stream"
        );
        Ok(stream_info)
    }

    /// Unsubscribes a viewer from `video_track_id` and signals their video egress task to close
    /// any open GOP stream for that track.
    pub async fn unsubscribe_video(
        &self,
        viewer_user_id: &str,
        viewer_connection_id: u64,
        video_track_id: u32,
    ) -> Result<(), SfuError> {
        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(viewer_user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        if !room
            .peers
            .get(viewer_user_id)
            .is_some_and(|p| p.connection_id == viewer_connection_id)
        {
            return Err(SfuError::NotInVoice);
        }

        if let Some(stream) = room.streams.get_mut(&video_track_id)
            && stream
                .subscribers
                .get(viewer_user_id)
                .is_some_and(|s| s.connection_id == viewer_connection_id)
        {
            stream.subscribers.remove(viewer_user_id);
            send_stream_viewers(&room.peers, &channel_id, stream);
        }

        if let Some(viewer) = room.peers.get(viewer_user_id) {
            send_track_ended(&viewer.video_tx, video_track_id);
        }

        info!(%viewer_user_id, %channel_id, video_track_id, "peer unsubscribed from video stream");
        Ok(())
    }

    /// Forwards a viewer's PLI (`RequestKeyframe`) to the stream publisher, rate-limited per track
    /// to prevent encoder flooding. Returns `true` if the PLI was delivered.
    pub async fn request_keyframe(
        &self,
        requester_user_id: &str,
        requester_connection_id: u64,
        video_track_id: u32,
    ) -> bool {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(requester_user_id) else {
            return false;
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return false;
        };
        if !room
            .peers
            .get(requester_user_id)
            .is_some_and(|p| p.connection_id == requester_connection_id)
        {
            return false;
        }
        let Some(stream) = room.streams.get(&video_track_id) else {
            return false;
        };
        let is_subscriber = stream
            .subscribers
            .get(requester_user_id)
            .is_some_and(|s| s.connection_id == requester_connection_id);
        if !is_subscriber {
            debug!(
                %requester_user_id,
                video_track_id,
                "ignored keyframe request from non-subscribed peer"
            );
            return false;
        }
        self.try_send_rate_limited_pli(room, channel_id, stream)
    }

    /// Checks whether `(sender_user_id, connection_id)` owns the published video track named in
    /// `header` so unauthorized unidirectional QUIC streams are rejected immediately.
    pub async fn validate_video_gop_publisher(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        header: &VideoGopHeader,
    ) -> bool {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
            return false;
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return false;
        };
        room.streams.get(&header.track_id).is_some_and(|stream| {
            stream.info.owner_user_id == sender_user_id
                && stream.owner_connection_id == connection_id
        })
    }

    /// Begins zero-copy GOP fanout for a validated publisher uni-stream.
    pub async fn forward_video_gop_start(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        header: VideoGopHeader,
        raw_header: Bytes,
    ) -> ForwardStats {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(stream) = room.streams.get(&header.track_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        if stream.info.owner_user_id != sender_user_id
            || stream.owner_connection_id != connection_id
        {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }
        if !stream.try_advance_gop(header.gop_id) {
            debug!(
                %sender_user_id,
                track_id = header.track_id,
                gop_id = header.gop_id,
                latest_gop = stream.latest_gop.load(Ordering::Relaxed),
                "dropped GOP that started after a newer one"
            );
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        let mut stats = ForwardStats::default();
        let mut trigger_pli = false;
        for (viewer_id, sub) in &stream.subscribers {
            let Some(peer) = room.peers.get(viewer_id) else {
                continue;
            };
            if peer.connection_id != sub.connection_id {
                continue;
            }
            sub.dropped_gop.store(NO_DROPPED_GOP, Ordering::Relaxed);
            match peer.video_tx.try_send(ViewerVideoMessage::StartGop {
                header,
                raw_header: raw_header.clone(),
            }) {
                Ok(()) => stats.delivered += 1,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    sub.mark_gop_dropped(header.gop_id);
                    trigger_pli = true;
                    stats.dropped += 1;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    sub.mark_gop_dropped(header.gop_id);
                    stats.dropped += 1;
                }
            }
        }
        if trigger_pli {
            let _ = self.try_send_rate_limited_pli(room, channel_id, stream);
        }
        stats
    }

    /// Fans out one encoded video frame (`raw_frame_header` + zero-copy `payload`) to all
    /// subscribed viewers without decoding or blocking on congested viewers.
    pub async fn forward_video_frame(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        track_id: u32,
        gop_id: u32,
        raw_frame_header: Bytes,
        payload: Bytes,
    ) -> ForwardStats {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(stream) = room.streams.get(&track_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        if stream.info.owner_user_id != sender_user_id
            || stream.owner_connection_id != connection_id
        {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }
        if !stream.is_current_gop(gop_id) {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        let frame_bytes = raw_frame_header.len() + payload.len();
        if self.egress.is_limited() {
            stream.ingress.record(frame_bytes);
        }
        let mut stats = ForwardStats::default();
        let mut trigger_pli = false;
        let gop_u64 = u64::from(gop_id);
        // Viewers late in the order are the first to go without when the egress budget runs
        // out, so each GOP starts at a different viewer.
        let viewers = stream.subscribers.len();
        let first = gop_id as usize % viewers.max(1);
        for (viewer_id, sub) in stream.subscribers.iter().cycle().skip(first).take(viewers) {
            let Some(peer) = room.peers.get(viewer_id) else {
                continue;
            };
            if peer.connection_id != sub.connection_id {
                continue;
            }
            if sub.dropped_gop.load(Ordering::Relaxed) == gop_u64 {
                stats.dropped += 1;
                continue;
            }
            if !self.egress.try_spend(frame_bytes) {
                // The viewer resumes at the next GOP's keyframe. No PLI: an early keyframe
                // would only cost more of the budget.
                if sub.mark_gop_dropped(gop_id) {
                    debug!(
                        %viewer_id,
                        track_id,
                        gop_id,
                        "skipping the rest of a GOP for a viewer at the egress limit"
                    );
                }
                stats.dropped += 1;
                continue;
            }
            match peer.video_tx.try_send(ViewerVideoMessage::Frame {
                track_id,
                gop_id,
                raw_frame_header: raw_frame_header.clone(),
                payload: payload.clone(),
            }) {
                Ok(()) => stats.delivered += 1,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Skip remaining P-frames of this GOP for this lagging viewer and send a
                    // rate-limited PLI so their picture recovers in ~1 RTT rather than 2 s.
                    if sub.mark_gop_dropped(gop_id) {
                        trigger_pli = true;
                    }
                    stats.dropped += 1;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    sub.mark_gop_dropped(gop_id);
                    stats.dropped += 1;
                }
            }
        }
        if trigger_pli {
            let _ = self.try_send_rate_limited_pli(room, channel_id, stream);
        }
        stats
    }

    /// Signals subscribed viewers to gracefully `finish()` the completed GOP stream.
    pub async fn forward_video_gop_end(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        track_id: u32,
        gop_id: u32,
    ) -> ForwardStats {
        let inner = self.inner.read().await;
        let Some(room) = inner
            .user_room
            .get(sender_user_id)
            .and_then(|ch| inner.rooms.get(ch))
        else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(stream) = room.streams.get(&track_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        if stream.info.owner_user_id != sender_user_id
            || stream.owner_connection_id != connection_id
        {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }
        if !stream.is_current_gop(gop_id) {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        let mut stats = ForwardStats::default();
        let gop_u64 = u64::from(gop_id);
        for (viewer_id, sub) in &stream.subscribers {
            let Some(peer) = room.peers.get(viewer_id) else {
                continue;
            };
            if peer.connection_id != sub.connection_id {
                continue;
            }
            if sub.dropped_gop.load(Ordering::Relaxed) == gop_u64 {
                continue;
            }
            match peer
                .video_tx
                .try_send(ViewerVideoMessage::EndGop { track_id, gop_id })
            {
                Ok(()) => stats.delivered += 1,
                Err(_) => stats.dropped += 1,
            }
        }
        stats
    }

    /// Bytes per second of media the server sends: recent audio, plus each video stream's
    /// rate once per viewer. Counts what viewers would get even while the egress limit holds
    /// some of it back.
    fn projected_egress(&self, rooms: &HashMap<String, VoiceRoom>) -> u64 {
        let video: u64 = rooms
            .values()
            .flat_map(|room| room.streams.values())
            .map(|stream| {
                stream
                    .ingress
                    .bytes_per_sec()
                    .saturating_mul(stream.subscribers.len() as u64)
            })
            .fold(0, u64::saturating_add);
        video.saturating_add(self.audio_egress.bytes_per_sec())
    }

    fn try_send_rate_limited_pli(
        &self,
        room: &VoiceRoom,
        channel_id: &str,
        stream: &ActiveVideoStream,
    ) -> bool {
        let now_ms = self.now_ms();
        let min_gap = PLI_MIN_INTERVAL.as_millis() as u64;
        loop {
            let prev = stream.last_pli_ms.load(Ordering::Relaxed);
            if prev != 0 && now_ms.saturating_sub(prev) < min_gap {
                return false;
            }
            if stream
                .last_pli_ms
                .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
        if let Some(owner) = room.peers.get(&stream.info.owner_user_id) {
            send_room_event(
                &owner.events_tx,
                &owner.user_id,
                VoiceRoomEvent {
                    channel_id: channel_id.to_string(),
                    event: Some(voice_room_event::Event::KeyframeRequestedTrackId(
                        stream.info.video_track_id,
                    )),
                },
            );
            return true;
        }
        false
    }
}
