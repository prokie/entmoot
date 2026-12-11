//! Zero-decode passthrough Selective Forwarding Unit (SFU).
//!
//! Routes live audio datagrams and MoQ-style GOP-per-QUIC-stream video frames verbatim using
//! reference-counted [`bytes::Bytes`] buffers without decoding or transcoding media payloads.
//!
//! Internally the crate is split by domain:
//! - `types` — public errors, transport sink trait, and signaling/media descriptors.
//! - `room` — in-memory room state, subscriber GOP tracking, and event fanout helpers.
//! - `voice` — voice room membership, moderation, audio datagram routing, and active speakers.
//! - `video` — video stream signaling, viewer subscriptions, PLI rate limiting, and GOP fanout.
//! - `egress` — server-wide egress token bucket and rate metering.

mod egress;
mod room;
#[cfg(test)]
mod tests;
mod types;
mod video;
mod voice;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use entmoot_proto::wire::VoiceChannelParticipants;
use tokio::sync::{RwLock, broadcast};

pub use crate::egress::EgressBudget;
pub use crate::types::{
    DatagramSendError, DatagramSink, ForwardStats, JoinVoiceOutcome, JoinVoicePeer, PublishedTrack,
    SfuError, StartVideoStreamParams, TrackKind, ViewerVideoMessage,
};

use crate::egress::RateMeter;
use crate::room::RegistryInner;

/// Interval between the active-speaker sweeps run by [`SfuRegistry::spawn_active_speaker_task`].
pub const ACTIVE_SPEAKER_SWEEP_INTERVAL: Duration = Duration::from_millis(50);

/// Updates a [`SfuRegistry::subscribe_voice_channels`] receiver may fall behind by before it
/// lags and has to resubscribe.
const VOICE_CHANNEL_UPDATES_CAPACITY: usize = 256;

/// Thread-safe in-memory SFU registry managing active voice rooms, video streams, and zero-copy
/// packet routing.
pub struct SfuRegistry {
    pub(crate) started_at: Instant,
    next_track_id: AtomicU32,
    pub(crate) inner: RwLock<RegistryInner>,
    /// Participant list of a voice channel, sent (under the write lock) whenever it changes.
    pub(crate) voice_channels_tx: broadcast::Sender<VoiceChannelParticipants>,
    /// The server's upload budget. Audio is always sent and counted; video is sent while
    /// budget is left.
    pub(crate) egress: Arc<EgressBudget>,
    /// Voice and stream audio sent to peers. Only recorded with an egress limit.
    pub(crate) audio_egress: RateMeter,
}

impl Default for SfuRegistry {
    fn default() -> Self {
        Self::with_egress(Arc::new(EgressBudget::unlimited()))
    }
}

impl SfuRegistry {
    /// Creates a new shared [`SfuRegistry`] without an egress limit.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Creates a new shared [`SfuRegistry`] that keeps its media within `egress`. Voice is
    /// always forwarded. A viewer's video skips the rest of a GOP once the budget runs out, and
    /// [`Self::subscribe_video`] refuses viewers that would take the server past the limit.
    pub fn with_egress_budget(egress: Arc<EgressBudget>) -> Arc<Self> {
        Arc::new(Self::with_egress(egress))
    }

    fn with_egress(egress: Arc<EgressBudget>) -> Self {
        Self {
            started_at: Instant::now(),
            next_track_id: AtomicU32::new(1),
            inner: RwLock::new(RegistryInner {
                rooms: HashMap::new(),
                user_room: HashMap::new(),
            }),
            voice_channels_tx: broadcast::channel(VOICE_CHANNEL_UPDATES_CAPACITY).0,
            egress,
            audio_egress: RateMeter::new(),
        }
    }

    pub(crate) fn now_ms(&self) -> u64 {
        (self.started_at.elapsed().as_millis() as u64).max(1)
    }

    pub(crate) fn allocate_track_id(&self) -> u32 {
        loop {
            let id = self.next_track_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }
}
