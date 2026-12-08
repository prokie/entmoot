//! Share settings and codec/capability conversions between `entmoot-video` and the wire.

use entmoot_proto::media::VideoCodecId;
use entmoot_proto::wire::{ClientCapabilities, VideoCodec};
use entmoot_video::VideoCapabilities;

/// Resolution, framerate, bitrate, and audio settings for publishing a screen/game stream.
#[derive(Debug, Clone)]
pub struct ScreenShareConfig {
    /// Maximum encoded width (`0` = preserve native capture width, rounded to even).
    pub target_width: u32,
    /// Maximum encoded height (`0` = preserve native capture height, rounded to even).
    pub target_height: u32,
    /// Target framerate (`1..=240`, default `60`).
    pub fps_num: u32,
    /// Target video bitrate in kbps (e.g. `12_000` for 1080p60, `22_000` for 1440p60).
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds (default `2`).
    pub gop_secs: u32,
    /// Optional preferred codec (`None` = auto-pick best probed hardware-backed codec).
    pub codec: Option<VideoCodecId>,
    /// Enable 4:4:4 sharp desktop text encoding when supported by the selected encoder.
    pub chroma_444: bool,
    /// Prefer hardware GPU encoding before software fallback.
    pub prefer_hardware: bool,
    /// Optional OS capture source ID (used on Windows WGC; ignored on Linux XDG Portal).
    pub capture_source_id: Option<String>,
    /// Include the OS mouse cursor in captured frames.
    pub include_cursor: bool,
    /// Optional per-app or system audio source ID (`None` = video only, no paired audio track).
    pub audio_source_id: Option<String>,
    /// Stereo Opus bitrate in kbps for attached screen/game audio (default `256`).
    pub audio_bitrate_kbps: u32,
}

impl Default for ScreenShareConfig {
    fn default() -> Self {
        Self::preset_1080p60()
    }
}

impl ScreenShareConfig {
    /// `1080p60 @ 12 Mbps` preset (ideal general-purpose stream quality).
    pub fn preset_1080p60() -> Self {
        Self {
            target_width: 1920,
            target_height: 1080,
            fps_num: 60,
            bitrate_kbps: 12_000,
            gop_secs: 2,
            codec: None,
            chroma_444: false,
            prefer_hardware: true,
            capture_source_id: None,
            include_cursor: true,
            audio_source_id: None,
            audio_bitrate_kbps: 256,
        }
    }

    /// `1440p60 @ 22 Mbps` preset (high-detail gaming & desktop sharing on fiber).
    pub fn preset_1440p60() -> Self {
        Self {
            target_width: 2560,
            target_height: 1440,
            fps_num: 60,
            bitrate_kbps: 22_000,
            ..Self::preset_1080p60()
        }
    }

    /// `4K60 @ 35 Mbps` preset (ultra-sharp 2160p60 sharing on gigabit fiber).
    pub fn preset_4k60() -> Self {
        Self {
            target_width: 3840,
            target_height: 2160,
            fps_num: 60,
            bitrate_kbps: 35_000,
            ..Self::preset_1080p60()
        }
    }

    /// Native capture resolution at 60 fps with caller-chosen bitrate in kbps.
    pub fn preset_native_60fps(bitrate_kbps: u32) -> Self {
        Self {
            target_width: 0,
            target_height: 0,
            fps_num: 60,
            bitrate_kbps,
            ..Self::preset_1080p60()
        }
    }
}

/// Resolution, framerate, bitrate, and device settings for publishing a webcam stream.
#[derive(Debug, Clone)]
pub struct WebcamShareConfig {
    /// Preferred capture and max encoded width in pixels (default `1280`).
    pub target_width: u32,
    /// Preferred capture and max encoded height in pixels (default `720`).
    pub target_height: u32,
    /// Target framerate (`1..=60`, default `30`).
    pub fps_num: u32,
    /// Target video bitrate in kbps (default `2_500` for 720p30).
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds (default `2`).
    pub gop_secs: u32,
    /// Optional preferred codec (`None` = auto-pick best probed hardware-backed codec).
    pub codec: Option<VideoCodecId>,
    /// Prefer hardware GPU encoding before software fallback.
    pub prefer_hardware: bool,
    /// Optional OS webcam device ID (`None` = saved preference or system default camera).
    pub device_id: Option<String>,
}

impl Default for WebcamShareConfig {
    fn default() -> Self {
        Self::preset_720p30()
    }
}

impl WebcamShareConfig {
    /// `720p30 @ 2.5 Mbps` preset (crisp default webcam quality).
    pub fn preset_720p30() -> Self {
        Self {
            target_width: 1280,
            target_height: 720,
            fps_num: 30,
            bitrate_kbps: 2_500,
            gop_secs: 2,
            codec: None,
            prefer_hardware: true,
            device_id: None,
        }
    }

    /// `1080p30 @ 4 Mbps` preset (high-definition webcam quality).
    pub fn preset_1080p30() -> Self {
        Self {
            target_width: 1920,
            target_height: 1080,
            fps_num: 30,
            bitrate_kbps: 4_000,
            ..Self::preset_720p30()
        }
    }
}

/// Computes aspect-preserving, even-aligned encode dimensions fitting within `(max_w, max_h)`
/// without ever upscaling beyond `(src_w, src_h)`.
///
/// Passing `max_w == 0 || max_h == 0` preserves native captured dimensions (rounded to even).
pub fn compute_encode_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = (src_w & !1).max(2);
    let sh = (src_h & !1).max(2);
    if max_w == 0 || max_h == 0 {
        return (sw, sh);
    }
    let mw = (max_w & !1).max(2);
    let mh = (max_h & !1).max(2);
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }

    let scale_w = f64::from(mw) / f64::from(sw);
    let scale_h = f64::from(mh) / f64::from(sh);
    let scale = scale_w.min(scale_h);

    let out_w = (((f64::from(sw) * scale).floor() as u32) & !1).clamp(2, mw);
    let out_h = (((f64::from(sh) * scale).floor() as u32) & !1).clamp(2, mh);
    (out_w, out_h)
}

/// Converts a binary media [`VideoCodecId`] to its Protobuf wire [`VideoCodec`] enum.
pub const fn proto_codec_from_video(codec: VideoCodecId) -> VideoCodec {
    match codec {
        VideoCodecId::Av1 => VideoCodec::Av1,
        VideoCodecId::Hevc => VideoCodec::Hevc,
        VideoCodecId::H264 => VideoCodec::H264,
    }
}

/// Converts a Protobuf wire `VideoCodec` integer into a [`VideoCodecId`].
pub fn video_codec_from_proto(raw: i32) -> Option<VideoCodecId> {
    match VideoCodec::try_from(raw).ok()? {
        VideoCodec::Av1 => Some(VideoCodecId::Av1),
        VideoCodec::Hevc => Some(VideoCodecId::Hevc),
        VideoCodec::H264 => Some(VideoCodecId::H264),
    }
}

/// Builds a [`ClientCapabilities`] advertisement from real probed FFmpeg video capabilities.
pub fn capabilities_to_proto(caps: &VideoCapabilities) -> ClientCapabilities {
    let mut encoders = Vec::new();
    for enc in &caps.encoders {
        let wire = proto_codec_from_video(enc.codec) as i32;
        if !encoders.contains(&wire) {
            encoders.push(wire);
        }
    }
    if encoders.is_empty() {
        encoders.push(VideoCodec::H264 as i32);
    }

    let mut decoders = Vec::new();
    for dec in &caps.decoders {
        let wire = proto_codec_from_video(dec.codec) as i32;
        if !decoders.contains(&wire) {
            decoders.push(wire);
        }
    }
    if decoders.is_empty() {
        decoders.push(VideoCodec::H264 as i32);
    }

    ClientCapabilities {
        supported_video_decoders: decoders,
        supported_video_encoders: encoders,
        max_audio_bitrate_kbps: 510,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_encode_dimensions_preserves_aspect_and_avoids_upscaling() {
        // 4K -> 1080p bounding box
        assert_eq!(
            compute_encode_dimensions(3840, 2160, 1920, 1080),
            (1920, 1080)
        );
        // 1440p -> 1080p bounding box
        assert_eq!(
            compute_encode_dimensions(2560, 1440, 1920, 1080),
            (1920, 1080)
        );
        // 21:9 ultrawide -> fits within 1920x1080 without distortion
        assert_eq!(
            compute_encode_dimensions(3440, 1440, 1920, 1080),
            (1920, 802)
        );
        // Small window never upscales, odd dims truncated to even
        assert_eq!(
            compute_encode_dimensions(1201, 799, 1920, 1080),
            (1200, 798)
        );
        // Native mode (`0 x 0`) preserves source dims
        assert_eq!(compute_encode_dimensions(2560, 1440, 0, 0), (2560, 1440));
    }
}
