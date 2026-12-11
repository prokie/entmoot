//! Sender-side voice activity gate (hysteresis noise gate + Push-to-Talk + Open Mic).

/// Minimum RMS floor used when converting linear amplitude to dBFS (avoids `-inf`).
const MIN_RMS_FLOOR: f32 = 1e-6;

/// Sender microphone transmission gating mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputMode {
    /// Transmit whenever speech exceeds the noise-gate threshold (with hysteresis & hold tail).
    VoiceActivity {
        /// RMS threshold in dBFS required to open the gate (e.g. `-40.0`).
        open_threshold_dbfs: f32,
        /// Lower RMS threshold in dBFS below which the hold timer begins (e.g. `-46.0`).
        close_threshold_dbfs: f32,
        /// Number of consecutive quiet frames to keep transmitting before closing (e.g. 24 = 240 ms at 10 ms frames).
        hold_frames: u16,
    },
    /// Transmit only while the user's Push-to-Talk key is held (plus a short release tail).
    PushToTalk {
        /// Extra frames kept open after releasing the PTT key so word endings aren't clipped.
        release_tail_frames: u16,
    },
    /// Always transmit microphone audio (bypassing gate; Opus DTX still trims pure silence).
    OpenMic,
}

impl Default for InputMode {
    fn default() -> Self {
        Self::VoiceActivity {
            open_threshold_dbfs: -40.0,
            close_threshold_dbfs: -46.0,
            hold_frames: 24,
        }
    }
}

/// Per-frame output from [`VoiceActivityGate::process`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GateDecision {
    /// True if this frame should be Opus-encoded and transmitted to the SFU.
    pub should_transmit: bool,
    /// Instantaneous linear RMS amplitude of the input microphone frame.
    pub rms_level: f32,
    /// Instantaneous level in dBFS (`-120.0..=0.0+`).
    pub dbfs: f32,
}

/// Stateful sender voice gate supporting hysteresis VAD, Push-to-Talk, and Open Mic modes.
#[derive(Debug, Clone)]
pub struct VoiceActivityGate {
    mode: InputMode,
    open: bool,
    hold_remaining: u16,
}

impl VoiceActivityGate {
    /// Creates a new [`VoiceActivityGate`] configured for `mode`.
    pub const fn new(mode: InputMode) -> Self {
        Self {
            mode,
            open: false,
            hold_remaining: 0,
        }
    }

    /// Returns the currently active [`InputMode`].
    pub const fn mode(&self) -> InputMode {
        self.mode
    }

    /// Switches gating mode at runtime, resetting any active hold tail.
    pub fn set_mode(&mut self, mode: InputMode) {
        self.mode = mode;
        self.open = false;
        self.hold_remaining = 0;
    }

    /// Evaluates one microphone PCM frame and returns whether it should be transmitted.
    pub fn process(&mut self, pcm: &[f32], ptt_pressed: bool) -> GateDecision {
        let rms_level = frame_rms(pcm);
        let dbfs = 20.0 * rms_level.max(MIN_RMS_FLOOR).log10();

        let should_transmit = match self.mode {
            InputMode::OpenMic => {
                self.open = true;
                self.hold_remaining = 0;
                true
            }
            InputMode::PushToTalk {
                release_tail_frames,
            } => {
                if ptt_pressed {
                    self.open = true;
                    self.hold_remaining = release_tail_frames;
                    true
                } else if self.hold_remaining > 0 {
                    self.hold_remaining -= 1;
                    self.open = true;
                    true
                } else {
                    self.open = false;
                    false
                }
            }
            InputMode::VoiceActivity {
                open_threshold_dbfs,
                close_threshold_dbfs,
                hold_frames,
            } => {
                let close_db = close_threshold_dbfs.min(open_threshold_dbfs);
                if dbfs >= open_threshold_dbfs {
                    self.open = true;
                    self.hold_remaining = hold_frames;
                    true
                } else if self.open && dbfs >= close_db {
                    self.hold_remaining = hold_frames;
                    true
                } else if self.open && self.hold_remaining > 0 {
                    self.hold_remaining -= 1;
                    true
                } else {
                    self.open = false;
                    false
                }
            }
        };

        GateDecision {
            should_transmit,
            rms_level,
            dbfs,
        }
    }
}

fn frame_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_hysteresis_and_hold_prevent_tail_chopping() {
        let mut gate = VoiceActivityGate::new(InputMode::VoiceActivity {
            open_threshold_dbfs: -30.0,
            close_threshold_dbfs: -36.0,
            hold_frames: 2,
        });

        let silence = [0.0f32; 480];
        let loud = [0.1f32; 480]; // -20 dBFS
        let mid = [0.02f32; 480]; // ~ -34 dBFS (between close & open)

        // Quiet frame stays closed.
        assert!(!gate.process(&silence, false).should_transmit);
        // Mid frame below open threshold stays closed while gate is closed.
        assert!(!gate.process(&mid, false).should_transmit);
        // Loud frame opens gate.
        assert!(gate.process(&loud, false).should_transmit);
        // Mid frame stays open because it is above close_threshold_dbfs.
        assert!(gate.process(&mid, false).should_transmit);
        // Two silence frames stay open during hold tail, third closes.
        assert!(gate.process(&silence, false).should_transmit);
        assert!(gate.process(&silence, false).should_transmit);
        assert!(!gate.process(&silence, false).should_transmit);
    }

    #[test]
    fn ptt_respects_key_state_and_release_tail() {
        let mut gate = VoiceActivityGate::new(InputMode::PushToTalk {
            release_tail_frames: 1,
        });
        let loud = [0.5f32; 480];

        assert!(!gate.process(&loud, false).should_transmit);
        assert!(gate.process(&loud, true).should_transmit);
        // Release tail keeps 1 frame open, then closes.
        assert!(gate.process(&loud, false).should_transmit);
        assert!(!gate.process(&loud, false).should_transmit);
    }
}
