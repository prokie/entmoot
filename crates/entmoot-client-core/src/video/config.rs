//! Share settings and codec/capability conversions between `entmoot-video` and the wire.

use std::ops::RangeInclusive;

use entmoot_proto::media::VideoCodecId;
use entmoot_proto::wire::{ClientCapabilities, VideoCodec, VideoStreamKind, VoiceParticipant};
use entmoot_video::VideoCapabilities;
use serde::{Deserialize, Serialize};

/// Resolution, framerate and bitrate the user picked for one kind of outgoing stream (screen
/// share or camera), saved in `config.toml` and applied when the stream starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamQuality {
    /// Height of the 16:9 box the video is scaled down to fit, never up (`0` = the source's own
    /// size; screen shares only).
    pub max_height: u32,
    /// Target framerate.
    pub fps: u32,
    /// Target video bitrate in kbps.
    pub bitrate_kbps: u32,
}

impl Default for StreamQuality {
    fn default() -> Self {
        Self::SCREEN_DEFAULT
    }
}

impl StreamQuality {
    /// Screen share default: 1080p60 at 12 Mbps.
    pub const SCREEN_DEFAULT: Self = Self {
        max_height: 1080,
        fps: 60,
        bitrate_kbps: 12_000,
    };

    /// Camera default: 720p30 at 2.5 Mbps.
    pub const WEBCAM_DEFAULT: Self = Self {
        max_height: 720,
        fps: 30,
        bitrate_kbps: 2_500,
    };

    /// The default quality for `kind`.
    pub fn default_for(kind: VideoStreamKind) -> Self {
        match kind {
            VideoStreamKind::VideoStreamScreen => Self::SCREEN_DEFAULT,
            VideoStreamKind::VideoStreamWebcam => Self::WEBCAM_DEFAULT,
        }
    }

    /// Bitrates in kbps a `kind` stream can be set to.
    pub fn bitrate_range_kbps(kind: VideoStreamKind) -> RangeInclusive<u32> {
        match kind {
            VideoStreamKind::VideoStreamScreen => 1_000..=50_000,
            VideoStreamKind::VideoStreamWebcam => 300..=8_000,
        }
    }

    /// `max_height` and `fps` with the bitrate recommended for them.
    pub fn recommended(kind: VideoStreamKind, max_height: u32, fps: u32) -> Self {
        let q = Self {
            max_height,
            fps,
            bitrate_kbps: 0,
        }
        .sanitized(kind);
        // Bitrate at the kind's base framerate, then scaled: doubling the framerate costs about
        // half again as much, since consecutive frames differ less.
        let (base_kbps, base_fps, step) = match kind {
            VideoStreamKind::VideoStreamScreen => {
                let kbps = match q.max_height {
                    1..=720 => 6_000,
                    721..=1080 => 12_000,
                    // The source's own size is unknown here, so it gets the 1440p bitrate.
                    0 | 1081..=1440 => 22_000,
                    _ => 35_000,
                };
                (kbps, 60, 500)
            }
            VideoStreamKind::VideoStreamWebcam => {
                let kbps = match q.max_height {
                    0..=480 => 1_200,
                    481..=720 => 2_500,
                    _ => 4_000,
                };
                (kbps, 30, 250)
            }
        };
        let scaled = base_kbps * (base_fps + q.fps) / (2 * base_fps);
        Self {
            bitrate_kbps: (scaled + step / 2) / step * step,
            ..q
        }
        .sanitized(kind)
    }

    /// Clamps every value (for example from a hand-edited `config.toml`) into what a `kind`
    /// stream accepts.
    pub fn sanitized(self, kind: VideoStreamKind) -> Self {
        let range = Self::bitrate_range_kbps(kind);
        let (max_height, fps) = match kind {
            VideoStreamKind::VideoStreamScreen => (
                if self.max_height == 0 {
                    0
                } else {
                    self.max_height.clamp(240, 4320)
                },
                self.fps.clamp(1, 240),
            ),
            VideoStreamKind::VideoStreamWebcam => {
                (self.max_height.clamp(240, 2160), self.fps.clamp(1, 60))
            }
        };
        Self {
            max_height,
            fps,
            bitrate_kbps: self.bitrate_kbps.clamp(*range.start(), *range.end()),
        }
    }

    /// Width of the 16:9 box for [`Self::max_height`], rounded down to even.
    fn max_width(self) -> u32 {
        (self.max_height * 16 / 9) & !1
    }
}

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
    /// Optional preferred codec (`None` = auto-negotiate the best codec from local hardware
    /// encoders and the other voice participants' advertised decoders).
    pub codec: Option<VideoCodecId>,
    /// Enable 4:4:4 sharp desktop text encoding when supported by the selected encoder.
    pub chroma_444: bool,
    /// Prefer hardware GPU encoding before software fallback.
    pub prefer_hardware: bool,
    /// Optional OS capture source ID (used on Windows WGC; ignored on Linux XDG Portal).
    pub capture_source_id: Option<String>,
    /// Show the OS source picker even when the last shared source could be restored without
    /// it (Linux ScreenCast portal).
    pub choose_new_source: bool,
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
    /// The default config with `quality`'s resolution, framerate and bitrate.
    pub fn with_quality(quality: StreamQuality) -> Self {
        let q = quality.sanitized(VideoStreamKind::VideoStreamScreen);
        Self {
            target_width: q.max_width(),
            target_height: q.max_height,
            fps_num: q.fps,
            bitrate_kbps: q.bitrate_kbps,
            ..Self::default()
        }
    }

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
            choose_new_source: false,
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
    /// Optional preferred codec (`None` = auto-negotiate the best codec from local hardware
    /// encoders and the other voice participants' advertised decoders).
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
    /// The default config with `quality`'s resolution, framerate and bitrate.
    pub fn with_quality(quality: StreamQuality) -> Self {
        let q = quality.sanitized(VideoStreamKind::VideoStreamWebcam);
        Self {
            target_width: q.max_width(),
            target_height: q.max_height,
            fps_num: q.fps,
            bitrate_kbps: q.bitrate_kbps,
            ..Self::default()
        }
    }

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

/// Minimum even dimension accepted by `entmoot-video` encoders (`16..=7680` × `16..=4320`).
const MIN_ENCODE_DIM: u32 = 16;

/// Computes aspect-preserving, even-aligned encode dimensions fitting within `(max_w, max_h)`
/// without ever upscaling beyond `(src_w, src_h)` (except clamping up to [`MIN_ENCODE_DIM`]).
///
/// Passing `max_w == 0 || max_h == 0` preserves native captured dimensions (rounded to even).
pub fn compute_encode_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = (src_w & !1).max(MIN_ENCODE_DIM);
    let sh = (src_h & !1).max(MIN_ENCODE_DIM);
    if max_w == 0 || max_h == 0 {
        return (sw, sh);
    }
    let mw = (max_w & !1).max(MIN_ENCODE_DIM);
    let mh = (max_h & !1).max(MIN_ENCODE_DIM);
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }

    let scale_w = f64::from(mw) / f64::from(sw);
    let scale_h = f64::from(mh) / f64::from(sh);
    let scale = scale_w.min(scale_h);

    let out_w = (((f64::from(sw) * scale).floor() as u32) & !1).clamp(MIN_ENCODE_DIM, mw);
    let out_h = (((f64::from(sh) * scale).floor() as u32) & !1).clamp(MIN_ENCODE_DIM, mh);
    (out_w, out_h)
}

/// Converts a binary media [`VideoCodecId`] to its Protobuf wire [`VideoCodec`] enum.
pub const fn proto_codec_from_video(codec: VideoCodecId) -> VideoCodec {
    codec.to_wire()
}

/// Converts a Protobuf wire `VideoCodec` integer into a [`VideoCodecId`].
pub fn video_codec_from_proto(raw: i32) -> Option<VideoCodecId> {
    VideoCodec::try_from(raw).ok().map(VideoCodecId::from)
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

/// Extracts the distinct [`VideoCodecId`]s a peer advertised as decodable.
///
/// Unknown wire values are ignored; returns an empty `Vec` if the peer advertised no
/// capabilities (for example from a server that predates capability relay or a headless client
/// that sent empty capabilities).
pub fn participant_decoder_codecs(caps: Option<&ClientCapabilities>) -> Vec<VideoCodecId> {
    let Some(caps) = caps else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(caps.supported_video_decoders.len());
    for &raw in &caps.supported_video_decoders {
        if let Some(codec) = video_codec_from_proto(raw)
            && !out.contains(&codec)
        {
            out.push(codec);
        }
    }
    out
}

/// Picks the best outgoing video codec for the current voice room using the publisher's probed
/// [`VideoCapabilities`] and the other participants' relayed [`ClientCapabilities`].
///
/// The publisher's own participant entry is excluded. Peers without advertised decoder
/// capabilities do not constrain the selection.
pub fn negotiate_codec_for_participants(
    local_caps: &VideoCapabilities,
    participants: &[VoiceParticipant],
    self_user_id: &str,
) -> VideoCodecId {
    let viewer_vecs: Vec<Vec<VideoCodecId>> = participants
        .iter()
        .filter(|p| p.user_id != self_user_id)
        .map(|p| participant_decoder_codecs(p.capabilities.as_ref()))
        .filter(|decoders| !decoders.is_empty())
        .collect();
    let viewer_slices: Vec<&[VideoCodecId]> = viewer_vecs.iter().map(Vec::as_slice).collect();
    local_caps.best_codec_for_viewers(&viewer_slices)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: VideoStreamKind = VideoStreamKind::VideoStreamScreen;
    const WEBCAM: VideoStreamKind = VideoStreamKind::VideoStreamWebcam;

    #[test]
    fn recommended_stream_bitrates_match_the_presets() {
        // The defaults are the recommendations for their resolution and framerate.
        assert_eq!(
            StreamQuality::recommended(SCREEN, 1080, 60),
            StreamQuality::SCREEN_DEFAULT
        );
        assert_eq!(
            StreamQuality::recommended(WEBCAM, 720, 30),
            StreamQuality::WEBCAM_DEFAULT
        );
        let kbps = |kind, height, fps| StreamQuality::recommended(kind, height, fps).bitrate_kbps;
        assert_eq!(kbps(SCREEN, 1440, 60), 22_000);
        assert_eq!(kbps(SCREEN, 2160, 60), 35_000);
        assert_eq!(kbps(SCREEN, 1080, 30), 9_000);
        assert_eq!(kbps(SCREEN, 720, 15), 4_000);
        assert_eq!(kbps(WEBCAM, 1080, 30), 4_000);
        assert_eq!(kbps(WEBCAM, 1080, 60), 6_000);
        // 4K120 would be 52.5 Mbps, above the highest bitrate offered.
        assert_eq!(kbps(SCREEN, 2160, 120), 50_000);
        // Out-of-range input is clamped before it is used.
        assert_eq!(
            StreamQuality::recommended(WEBCAM, 0, u32::MAX),
            StreamQuality::recommended(WEBCAM, 240, 60)
        );
    }

    #[test]
    fn stream_quality_is_clamped_per_kind() {
        let wild = StreamQuality {
            max_height: 0,
            fps: 1_000,
            bitrate_kbps: 1,
        };
        assert_eq!(
            wild.sanitized(SCREEN),
            StreamQuality {
                max_height: 0,
                fps: 240,
                bitrate_kbps: 1_000,
            }
        );
        // A camera has no "source size", so 0 becomes the smallest height.
        assert_eq!(
            wild.sanitized(WEBCAM),
            StreamQuality {
                max_height: 240,
                fps: 60,
                bitrate_kbps: 300,
            }
        );
    }

    #[test]
    fn share_configs_take_the_saved_stream_quality() {
        let screen = ScreenShareConfig::with_quality(StreamQuality {
            max_height: 1440,
            fps: 30,
            bitrate_kbps: 15_000,
        });
        assert_eq!((screen.target_width, screen.target_height), (2560, 1440));
        assert_eq!((screen.fps_num, screen.bitrate_kbps), (30, 15_000));

        let source = ScreenShareConfig::with_quality(StreamQuality::recommended(SCREEN, 0, 60));
        assert_eq!((source.target_width, source.target_height), (0, 0));

        let webcam = WebcamShareConfig::with_quality(StreamQuality::WEBCAM_DEFAULT);
        assert_eq!((webcam.target_width, webcam.target_height), (1280, 720));
        assert_eq!((webcam.fps_num, webcam.bitrate_kbps), (30, 2_500));
    }

    #[test]
    fn compute_encode_dimensions_clamps_to_encoder_minimum() {
        assert_eq!(compute_encode_dimensions(4, 4, 0, 0), (16, 16));
        assert_eq!(compute_encode_dimensions(2, 100, 1920, 1080), (16, 100));
        assert_eq!(compute_encode_dimensions(4000, 10, 1920, 1080), (1920, 16));
        assert_eq!(compute_encode_dimensions(10, 4000, 1920, 1080), (16, 1080));
        assert_eq!(compute_encode_dimensions(4000, 4000, 4, 4), (16, 16));
    }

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

    #[test]
    fn negotiate_codec_for_participants_uses_viewer_decoders_and_excludes_self() {
        use entmoot_video::{EncoderBackendKind, ProbedEncoder};

        let hw_caps = VideoCapabilities {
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

        let peer = |user_id: &str, decoders: Option<Vec<i32>>| VoiceParticipant {
            user_id: user_id.to_string(),
            capabilities: decoders.map(|supported_video_decoders| ClientCapabilities {
                supported_video_decoders,
                ..ClientCapabilities::default()
            }),
            ..VoiceParticipant::default()
        };

        // Solo publisher: own decoder list (even if restricted) must not constrain selection.
        let solo = vec![peer("alice", Some(vec![VideoCodec::H264 as i32]))];
        assert_eq!(
            negotiate_codec_for_participants(&hw_caps, &solo, "alice"),
            VideoCodecId::Av1
        );

        // Viewer supports HEVC + H.264 -> downgrades from AV1 to HEVC.
        let with_hevc_viewer = vec![
            peer("alice", Some(vec![VideoCodec::H264 as i32])),
            peer(
                "bob",
                Some(vec![VideoCodec::Hevc as i32, VideoCodec::H264 as i32]),
            ),
        ];
        assert_eq!(
            negotiate_codec_for_participants(&hw_caps, &with_hevc_viewer, "alice"),
            VideoCodecId::Hevc
        );

        // Adding an H.264-only viewer negotiates down to H.264.
        let with_h264_viewer = vec![
            peer("alice", Some(vec![VideoCodec::Av1 as i32])),
            peer(
                "bob",
                Some(vec![VideoCodec::Hevc as i32, VideoCodec::H264 as i32]),
            ),
            peer("carol", Some(vec![VideoCodec::H264 as i32, 99])),
        ];
        assert_eq!(
            negotiate_codec_for_participants(&hw_caps, &with_h264_viewer, "alice"),
            VideoCodecId::H264
        );

        // Peers without advertised capabilities (older server or empty default) do not constrain.
        let with_unadvertised = vec![
            peer("alice", Some(vec![VideoCodec::Av1 as i32])),
            peer(
                "bob",
                Some(vec![VideoCodec::Av1 as i32, VideoCodec::H264 as i32]),
            ),
            peer("dave", None),
            peer("eve", Some(Vec::new())),
        ];
        assert_eq!(
            negotiate_codec_for_participants(&hw_caps, &with_unadvertised, "alice"),
            VideoCodecId::Av1
        );

        // Falls back to a software encoder if no hardware encoder matches the viewers.
        let mixed_caps = VideoCapabilities {
            encoders: vec![
                ProbedEncoder {
                    codec: VideoCodecId::Av1,
                    backend: EncoderBackendKind::Nvenc,
                    ffmpeg_name: "av1_nvenc".into(),
                },
                ProbedEncoder {
                    codec: VideoCodecId::H264,
                    backend: EncoderBackendKind::Software,
                    ffmpeg_name: "libx264".into(),
                },
            ],
            decoders: Vec::new(),
        };
        let h264_only = vec![peer("bob", Some(vec![VideoCodec::H264 as i32]))];
        assert_eq!(
            negotiate_codec_for_participants(&mixed_caps, &h264_only, "alice"),
            VideoCodecId::H264
        );
    }
}
