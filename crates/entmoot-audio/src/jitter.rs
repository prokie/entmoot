//! Per-track adaptive jitter buffer with wrapping sequence unwrapping, in-band FEC lookahead,
//! and DTX silence re-priming.

use std::collections::BTreeMap;

use bytes::Bytes;
use entmoot_proto::media::{AudioFlags, AudioPacketHeader};

/// Configuration knobs for [`JitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterBufferConfig {
    /// Minimum playout depth in frames (1 frame = 10 ms at default frame size).
    pub min_depth_frames: usize,
    /// Initial playout depth before starting playback (default 2 frames = 20 ms).
    pub initial_depth_frames: usize,
    /// Maximum adaptive depth under heavy jitter (default 16 frames = 160 ms).
    pub max_depth_frames: usize,
    /// Maximum consecutive PLC frames before returning to idle buffering (default 10 = 100 ms).
    pub max_consecutive_plc: usize,
    /// Number of consecutive clean playout frames before shrinking target depth by 1 (default 200 = 2 s).
    pub shrink_after_clean_frames: u32,
}

impl Default for JitterBufferConfig {
    fn default() -> Self {
        Self {
            min_depth_frames: 1,
            initial_depth_frames: 2,
            max_depth_frames: 16,
            max_consecutive_plc: 10,
            shrink_after_clean_frames: 200,
        }
    }
}

/// Live per-track jitter and packet-loss telemetry for voice diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitterStats {
    /// Total packets pushed into the buffer.
    pub packets_received: u64,
    /// Total encoded audio payload bytes pushed into the buffer.
    pub bytes_received: u64,
    /// Packets dropped because they arrived after their playout sequence had passed.
    pub packets_late: u64,
    /// Missing packets reconstructed via Opus in-band FEC from `seq + 1`.
    pub packets_fec_recovered: u64,
    /// Missing packets synthesized via Opus PLC.
    pub packets_concealed: u64,
    /// Packets trimmed to prevent latency drift or queue overflow.
    pub packets_trimmed: u64,
    /// Number of packets currently queued in the buffer.
    pub current_depth_frames: usize,
    /// Current adaptive playout depth target in frames.
    pub target_depth_frames: usize,
}

/// Result returned on each 10 ms / 20 ms playout tick by [`JitterBuffer::pop_next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopResult {
    /// Buffer is priming or idle during silence; caller should output zeros.
    Buffering,
    /// On-time encoded Opus packet ready for normal decoding.
    Packet(Bytes),
    /// Expected packet was lost, but `seq + 1` is buffered; caller should decode with `fec = true`.
    FecFromNext(Bytes),
    /// Packet is missing with no FEC lookahead available; caller should run Opus PLC.
    Conceal,
    /// DTX comfort-noise/silence marker received; caller should output silence.
    DtxSilence,
}

#[derive(Debug, Clone)]
struct BufferedPacket {
    payload: Bytes,
    is_dtx: bool,
}

/// Deterministic tick-driven adaptive jitter buffer for a single remote audio track.
pub struct JitterBuffer {
    cfg: JitterBufferConfig,
    packets: BTreeMap<u64, BufferedPacket>,
    primed: bool,
    next_playout_seq: Option<u64>,
    highest_rx_seq: Option<u64>,
    target_depth_frames: usize,
    clean_streak: u32,
    consecutive_misses: usize,
    stats: JitterStats,
}

impl JitterBuffer {
    /// Creates a new [`JitterBuffer`] with the supplied configuration.
    pub fn new(cfg: JitterBufferConfig) -> Self {
        let min_d = cfg.min_depth_frames.max(1);
        let max_d = cfg.max_depth_frames.max(min_d);
        let initial_d = cfg.initial_depth_frames.clamp(min_d, max_d);
        let normalized = JitterBufferConfig {
            min_depth_frames: min_d,
            initial_depth_frames: initial_d,
            max_depth_frames: max_d,
            ..cfg
        };
        let stats = JitterStats {
            target_depth_frames: initial_d,
            ..JitterStats::default()
        };
        Self {
            cfg: normalized,
            packets: BTreeMap::new(),
            primed: false,
            next_playout_seq: None,
            highest_rx_seq: None,
            target_depth_frames: initial_d,
            clean_streak: 0,
            consecutive_misses: 0,
            stats,
        }
    }

    /// Inserts an incoming audio packet (handles out-of-order delivery and 32-bit seq wraparound).
    pub fn push(&mut self, header: AudioPacketHeader, payload: Bytes) {
        self.stats.packets_received += 1;
        self.stats.bytes_received += payload.len() as u64;

        let seq = match self.highest_rx_seq.or(self.next_playout_seq) {
            Some(reference) => unwrap_seq32(header.seq, reference),
            None => u64::from(header.seq),
        };

        if let Some(playout) = self.next_playout_seq
            && self.primed
            && seq < playout
        {
            self.stats.packets_late += 1;
            self.clean_streak = 0;
            self.expand_target_depth();
            self.sync_depth_stats();
            return;
        }

        if self.highest_rx_seq.is_none_or(|h| seq > h) {
            self.highest_rx_seq = Some(seq);
        }

        let is_dtx = header.flags.contains(AudioFlags::DTX) || payload.len() <= 2;
        self.packets.insert(seq, BufferedPacket { payload, is_dtx });

        // Guard against unbounded queue growth under severe bursts.
        let hard_cap = self.cfg.max_depth_frames * 2;
        while self.packets.len() > hard_cap {
            if let Some((dropped_seq, _)) = self.packets.pop_first() {
                self.stats.packets_trimmed += 1;
                if let Some(playout) = self.next_playout_seq
                    && dropped_seq >= playout
                {
                    self.next_playout_seq = Some(dropped_seq + 1);
                }
            }
        }

        self.sync_depth_stats();
    }

    /// Advances the playout clock by one audio frame and returns what the decoder should render.
    pub fn pop_next(&mut self) -> PopResult {
        if !self.primed {
            let ready = self.packets.len() >= self.target_depth_frames
                || self.packets.values().next().is_some_and(|p| p.is_dtx);
            if !ready {
                self.sync_depth_stats();
                return PopResult::Buffering;
            }
            if let Some(&first_seq) = self.packets.keys().next() {
                self.next_playout_seq = Some(first_seq);
                self.primed = true;
                self.consecutive_misses = 0;
            }
        }

        // Trim excess backlog smoothly so latency snaps back after temporary network bursts.
        while self.packets.len() > self.target_depth_frames + 2 {
            if let Some((dropped_seq, _)) = self.packets.pop_first() {
                self.stats.packets_trimmed += 1;
                if let Some(playout) = self.next_playout_seq
                    && dropped_seq >= playout
                {
                    self.next_playout_seq = Some(dropped_seq + 1);
                }
            }
        }

        let Some(seq) = self.next_playout_seq else {
            self.primed = false;
            self.sync_depth_stats();
            return PopResult::Buffering;
        };

        if let Some(pkt) = self.packets.remove(&seq) {
            self.next_playout_seq = Some(seq + 1);
            self.consecutive_misses = 0;
            self.clean_streak += 1;
            if self.clean_streak >= self.cfg.shrink_after_clean_frames {
                self.clean_streak = 0;
                if self.target_depth_frames > self.cfg.min_depth_frames {
                    self.target_depth_frames -= 1;
                }
            }

            if pkt.is_dtx {
                if self.packets.is_empty() {
                    self.primed = false;
                    self.next_playout_seq = None;
                }
                self.sync_depth_stats();
                return PopResult::DtxSilence;
            }

            self.sync_depth_stats();
            return PopResult::Packet(pkt.payload);
        }

        // Packet `seq` is missing. Check if `seq + 1` is already buffered.
        if let Some(next_pkt) = self.packets.get(&(seq + 1)) {
            if next_pkt.is_dtx {
                // First end-of-speech DTX marker was dropped, but the trailing DTX marker arrived:
                // return to idle silence cleanly without running PLC or expanding target depth.
                self.packets.remove(&(seq + 1));
                if self.packets.is_empty() {
                    self.primed = false;
                    self.next_playout_seq = None;
                } else {
                    self.next_playout_seq = Some(seq + 2);
                }
                self.consecutive_misses = 0;
                self.sync_depth_stats();
                return PopResult::DtxSilence;
            }
            let fec_payload = next_pkt.payload.clone();
            self.next_playout_seq = Some(seq + 1);
            self.consecutive_misses = 0;
            self.clean_streak = 0;
            self.stats.packets_fec_recovered += 1;
            self.sync_depth_stats();
            return PopResult::FecFromNext(fec_payload);
        }

        // Neither `seq` nor `seq + 1` arrived: invoke PLC up to `max_consecutive_plc` frames.
        self.consecutive_misses += 1;
        self.clean_streak = 0;
        if self.consecutive_misses == 1 {
            self.expand_target_depth();
        }

        if self.consecutive_misses > self.cfg.max_consecutive_plc {
            self.primed = false;
            self.next_playout_seq = None;
            self.consecutive_misses = 0;
            self.sync_depth_stats();
            return PopResult::Buffering;
        }

        self.next_playout_seq = Some(seq + 1);
        self.stats.packets_concealed += 1;
        self.sync_depth_stats();
        PopResult::Conceal
    }

    /// Drops the queued packets and buffers anew from the next one that arrives, however much
    /// later that is. Nothing counts as lost or late.
    pub fn flush(&mut self) {
        self.packets.clear();
        self.primed = false;
        self.next_playout_seq = None;
        self.consecutive_misses = 0;
        self.sync_depth_stats();
    }

    /// Returns a snapshot of live jitter and recovery statistics.
    pub const fn stats(&self) -> JitterStats {
        self.stats
    }

    fn expand_target_depth(&mut self) {
        if self.target_depth_frames < self.cfg.max_depth_frames {
            self.target_depth_frames += 1;
        }
    }

    fn sync_depth_stats(&mut self) {
        self.stats.current_depth_frames = self.packets.len();
        self.stats.target_depth_frames = self.target_depth_frames;
    }
}

/// Unwraps a 32-bit wrapping sequence number relative to a 64-bit reference sequence number.
fn unwrap_seq32(seq: u32, reference: u64) -> u64 {
    let ref_low = reference as u32;
    let delta = seq.wrapping_sub(ref_low) as i32;
    reference.wrapping_add_signed(i64::from(delta))
}

#[cfg(test)]
mod tests {
    use entmoot_proto::media::AudioCodecId;

    use super::*;

    fn hdr(seq: u32, flags: AudioFlags) -> AudioPacketHeader {
        AudioPacketHeader {
            flags,
            codec: AudioCodecId::Opus,
            track_id: 1,
            seq,
            timestamp_us: u64::from(seq) * 20_000,
        }
    }

    #[test]
    fn reorders_out_of_order_packets_and_recovers_missing_via_fec() {
        let mut jb = JitterBuffer::new(JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        });

        // Push seq 1 before seq 0 (out-of-order) -> should prime and play 0 then 1.
        jb.push(hdr(1, AudioFlags::EMPTY), Bytes::from_static(b"pkt-1"));
        assert_eq!(jb.pop_next(), PopResult::Buffering);

        jb.push(hdr(0, AudioFlags::EMPTY), Bytes::from_static(b"pkt-0"));
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-0"))
        );
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-1"))
        );

        // Drop seq 2, push seq 3 -> should emit FecFromNext(pkt-3), then Packet(pkt-3).
        jb.push(hdr(3, AudioFlags::EMPTY), Bytes::from_static(b"pkt-3"));
        assert_eq!(
            jb.pop_next(),
            PopResult::FecFromNext(Bytes::from_static(b"pkt-3"))
        );
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-3"))
        );
        assert_eq!(jb.stats().packets_fec_recovered, 1);

        // Late arrival of seq 2 after playout passed it must be counted and dropped.
        jb.push(hdr(2, AudioFlags::EMPTY), Bytes::from_static(b"late-2"));
        assert_eq!(jb.stats().packets_late, 1);
    }

    #[test]
    fn handles_u32_sequence_wraparound_cleanly() {
        let mut jb = JitterBuffer::new(JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        });

        jb.push(
            hdr(u32::MAX, AudioFlags::EMPTY),
            Bytes::from_static(b"pkt-max"),
        );
        jb.push(hdr(0, AudioFlags::EMPTY), Bytes::from_static(b"pkt-zero"));
        jb.push(hdr(1, AudioFlags::EMPTY), Bytes::from_static(b"pkt-one"));

        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-max"))
        );
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-zero"))
        );
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-one"))
        );
    }

    #[test]
    fn plc_bounds_consecutive_losses_and_returns_to_buffering() {
        let mut jb = JitterBuffer::new(JitterBufferConfig {
            initial_depth_frames: 1,
            max_consecutive_plc: 2,
            ..JitterBufferConfig::default()
        });

        jb.push(hdr(0, AudioFlags::EMPTY), Bytes::from_static(b"pkt-0"));
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-0"))
        );
        assert_eq!(jb.pop_next(), PopResult::Conceal);
        assert_eq!(jb.pop_next(), PopResult::Conceal);
        assert_eq!(jb.pop_next(), PopResult::Buffering);
        assert_eq!(jb.stats().packets_concealed, 2);
        // A single dropout burst should grow target depth by at most 1 frame, not once per PLC tick.
        assert_eq!(jb.stats().target_depth_frames, 2);
    }

    #[test]
    fn a_flushed_buffer_resumes_after_a_gap_without_counting_loss() {
        let mut jb = JitterBuffer::new(JitterBufferConfig {
            initial_depth_frames: 1,
            ..JitterBufferConfig::default()
        });
        jb.push(hdr(0, AudioFlags::EMPTY), Bytes::from_static(b"pkt-0"));
        jb.push(hdr(1, AudioFlags::EMPTY), Bytes::from_static(b"pkt-1"));
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"pkt-0"))
        );

        jb.flush();
        assert_eq!(jb.stats().current_depth_frames, 0);
        assert_eq!(jb.pop_next(), PopResult::Buffering);

        jb.push(
            hdr(90_000, AudioFlags::EMPTY),
            Bytes::from_static(b"resumed"),
        );
        assert_eq!(
            jb.pop_next(),
            PopResult::Packet(Bytes::from_static(b"resumed"))
        );
        let stats = jb.stats();
        assert_eq!((stats.packets_concealed, stats.packets_late), (0, 0));
    }

    #[test]
    fn dtx_end_of_speech_pauses_never_trigger_plc_or_inflate_depth() {
        let mut jb = JitterBuffer::new(JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        });

        // Simulate 10 consecutive talkspurts separated by DTX pauses (including dropped first DTX).
        let mut seq = 0u32;
        for burst in 0..10 {
            jb.push(hdr(seq, AudioFlags::EMPTY), Bytes::from_static(b"speech-a"));
            jb.push(
                hdr(seq + 1, AudioFlags::EMPTY),
                Bytes::from_static(b"speech-b"),
            );
            assert_eq!(
                jb.pop_next(),
                PopResult::Packet(Bytes::from_static(b"speech-a"))
            );
            assert_eq!(
                jb.pop_next(),
                PopResult::Packet(Bytes::from_static(b"speech-b"))
            );

            if burst % 2 == 0 {
                // Both redundant DTX markers arrive cleanly.
                jb.push(hdr(seq + 2, AudioFlags::DTX), Bytes::new());
                jb.push(hdr(seq + 3, AudioFlags::DTX), Bytes::new());
                assert_eq!(jb.pop_next(), PopResult::DtxSilence);
                assert_eq!(jb.pop_next(), PopResult::DtxSilence);
            } else {
                // First DTX marker (seq + 2) is lost; only second (seq + 3) arrives.
                jb.push(hdr(seq + 3, AudioFlags::DTX), Bytes::new());
                assert_eq!(jb.pop_next(), PopResult::DtxSilence);
            }
            // Subsequent silent ticks stay in idle Buffering with no PLC.
            assert_eq!(jb.pop_next(), PopResult::Buffering);
            assert_eq!(jb.pop_next(), PopResult::Buffering);
            seq += 4;
        }

        assert_eq!(jb.stats().packets_concealed, 0);
        assert_eq!(jb.stats().target_depth_frames, 2);
    }
}
