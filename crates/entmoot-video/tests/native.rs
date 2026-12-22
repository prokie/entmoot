//! Tests the `ffmpeg_rs` backend against itself and against FFmpeg.
//!
//! They are apart from the unit tests because AMD's driver can break the AV1 decoders of a whole
//! process when FFmpeg closes one.

use std::sync::{Mutex, MutexGuard, PoisonError};

use entmoot_proto::media::VideoCodecId;
use entmoot_video::{
    EncodedVideoPacket, FfmpegVideoDecoder, FfmpegVideoEncoder, NativeVideoDecoder,
    NativeVideoEncoder, VideoDecoder, VideoEncoder, VideoEncoderConfig, VideoError, VideoFrame,
    probe_capabilities,
};

const CODECS: [VideoCodecId; 3] = [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1];

/// Only one test at a time may use the GPU: hardware decoders for AV1 and for other codecs must not
/// exist together on AMD GPUs.
fn lock_gpu() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn config(codec: VideoCodecId, width: u32, height: u32) -> VideoEncoderConfig {
    VideoEncoderConfig {
        width,
        height,
        bitrate_kbps: 4_000,
        ..VideoEncoderConfig::preset_1080p60(codec)
    }
}

/// A gradient that moves with every frame.
fn moving_picture(width: u32, height: u32, index: u32) -> VideoFrame {
    let mut frame = VideoFrame::new_bgra(width, height, u64::from(index) * 16_667);
    let shift = index * 5;
    for (i, pixel) in (0u32..).zip(frame.planes[0].as_chunks_mut::<4>().0) {
        let (x, y) = (i % width, i / width);
        // Triangle waves, which have no hard edges.
        let wave = |position: u32| (position % 510).abs_diff(255) as u8;
        *pixel = [wave(x + shift), wave(y + shift), wave(x + y), 255];
    }
    frame
}

/// Mean difference between the luma of a BGRA picture and that of its decoded version.
fn mean_luma_error(source: &VideoFrame, decoded: &VideoFrame) -> f64 {
    let pixels = source.planes[0].as_chunks::<4>().0;
    let total: f64 = pixels
        .iter()
        .zip(&decoded.planes[0])
        .map(|(&[b, g, r, _], &luma)| {
            let [b, g, r] = [b, g, r].map(f64::from);
            let expected = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
            (expected - f64::from(luma)).abs()
        })
        .sum();
    total / pixels.len() as f64
}

/// The encoders of this machine for `cfg`, those of `ffmpeg_rs` first.
fn encoders(cfg: VideoEncoderConfig) -> Vec<Box<dyn VideoEncoder>> {
    let mut encoders: Vec<Box<dyn VideoEncoder>> = Vec::new();
    if let Ok(encoder) = NativeVideoEncoder::open_hardware(cfg, None) {
        encoders.push(Box::new(encoder));
    }
    #[cfg(feature = "ffmpeg-rs-software")]
    if let Ok(encoder) = NativeVideoEncoder::open_software(cfg) {
        encoders.push(Box::new(encoder));
    }
    for prefer_hardware in [true, false] {
        let cfg = VideoEncoderConfig {
            prefer_hardware,
            ..cfg
        };
        if let Ok(encoder) = FfmpegVideoEncoder::open(cfg)
            && encoder.is_hardware() == prefer_hardware
        {
            encoders.push(Box::new(encoder));
        }
    }
    encoders
}

type OpenDecoder = fn(VideoCodecId) -> Result<Box<dyn VideoDecoder>, VideoError>;

/// The decoders of `ffmpeg_rs`.
const NATIVE_DECODERS: &[OpenDecoder] = &[
    |codec| Ok(Box::new(NativeVideoDecoder::open_hardware(codec)?)),
    #[cfg(feature = "ffmpeg-rs-software")]
    |codec| Ok(Box::new(NativeVideoDecoder::open_software(codec)?)),
];

/// FFmpeg's decoder. The hardware ones are left out, see the top of this file.
const FFMPEG_DECODER: OpenDecoder = |codec| Ok(Box::new(FfmpegVideoDecoder::open(codec, false)?));

/// Encodes `count` pictures starting with number `first`, each of which must result in one packet
/// at once.
fn encode(
    encoder: &mut dyn VideoEncoder,
    size: (u32, u32),
    first: u32,
    count: u32,
) -> Vec<(VideoFrame, EncodedVideoPacket)> {
    let label = encoder.backend_label();
    let encode = |index| {
        let picture = moving_picture(size.0, size.1, index);
        let mut packets = Vec::new();
        encoder
            .encode(&picture, &mut packets)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        // SVT-AV1 works on its own threads.
        for _ in 0..200 {
            if packets.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(1));
                encoder.poll(&mut packets).expect("poll");
            }
        }
        assert_eq!(packets.len(), 1, "{label}: picture {index}");
        assert_eq!(packets[0].pts_us, picture.pts_us, "{label}");
        (picture, packets.remove(0))
    };
    (first..first + count).map(encode).collect()
}

/// Decodes a stream, in which every packet must result in its picture at once.
fn check_stream(
    decoder: &mut dyn VideoDecoder,
    encoder: &str,
    stream: &[(VideoFrame, EncodedVideoPacket)],
) {
    let label = format!("{encoder} -> {}", decoder.backend_label());
    for (index, (picture, packet)) in stream.iter().enumerate() {
        if packet.is_keyframe {
            decoder.set_display_dimensions(picture.width, picture.height);
        }
        let mut decoded = Vec::new();
        decoder
            .decode(&packet.data, packet.pts_us, &mut decoded)
            .unwrap_or_else(|e| panic!("{label}: packet {index}: {e}"));
        assert_eq!(decoded.len(), 1, "{label}: packet {index}");
        let decoded = &decoded[0];
        decoded.validate().expect("valid picture");
        assert_eq!(
            (decoded.width, decoded.height, decoded.pts_us),
            (picture.width, picture.height, picture.pts_us),
            "{label}: packet {index}"
        );
        let error = mean_luma_error(picture, decoded);
        assert!(error < 3.0, "{label}: packet {index} is off by {error:.1}");
    }
}

/// Streams with a requested keyframe, another bitrate, and another size can be played whichever
/// library made them.
#[test]
fn streams_of_both_libraries_are_interchangeable() {
    let _guard = lock_gpu();
    for codec in CODECS {
        let mut streams = Vec::new();
        for mut encoder in encoders(config(codec, 640, 360)) {
            let encoder = encoder.as_mut();
            let mut stream = encode(encoder, (640, 360), 0, 4);
            encoder.request_keyframe();
            stream.extend(encode(encoder, (640, 360), 4, 3));
            encoder.set_bitrate_kbps(6_000).expect("set bitrate");
            stream.extend(encode(encoder, (640, 360), 7, 3));
            encoder.set_dimensions(854, 480).expect("set dimensions");
            stream.extend(encode(encoder, (854, 480), 10, 3));

            let label = encoder.backend_label();
            let is_native = encoder.name() == "ffmpeg_rs";
            if is_native {
                let is_keyframe: Vec<_> = stream.iter().map(|(_, p)| p.is_keyframe).collect();
                let expected: Vec<_> = (0..13).map(|i| [0, 4, 10].contains(&i)).collect();
                assert_eq!(is_keyframe, expected, "{label}");
            }
            streams.push((label, is_native, stream));
        }

        for open in NATIVE_DECODERS {
            for (encoder, _, stream) in &streams {
                if let Ok(mut decoder) = open(codec) {
                    check_stream(decoder.as_mut(), encoder, stream);
                }
            }
        }
        for (encoder, is_native, stream) in &streams {
            if *is_native && let Ok(mut decoder) = FFMPEG_DECODER(codec) {
                check_stream(decoder.as_mut(), encoder, stream);
            }
        }
    }
}

#[test]
fn bitrate_changes_without_a_keyframe() {
    let _guard = lock_gpu();
    for codec in CODECS {
        let cfg = VideoEncoderConfig {
            bitrate_kbps: 24_000,
            ..config(codec, 1280, 720)
        };
        for mut encoder in encoders(cfg) {
            if encoder.name() != "ffmpeg_rs" {
                continue;
            }
            // Weak noise needs as many bits as allowed. Strong noise needs more than 8 Mbit/s.
            let mut state = 1u32;
            let mut encode_noise = |encoder: &mut dyn VideoEncoder, first: u64| {
                let mut packets = Vec::new();
                for index in first..first + 60 {
                    let mut picture = VideoFrame::new_bgra(1280, 720, index * 16_667);
                    for pixel in picture.planes[0].as_chunks_mut::<4>().0 {
                        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        *pixel = [96 + (state >> 26) as u8; 4];
                    }
                    encoder.encode(&picture, &mut packets).expect("encode");
                }
                let keyframes = packets.iter().filter(|p| p.is_keyframe).count();
                let settled = packets.iter().skip(20).map(|p| p.data.len());
                (settled.sum::<usize>(), keyframes)
            };
            let (high, _) = encode_noise(encoder.as_mut(), 0);
            encoder.set_bitrate_kbps(8_000).expect("set bitrate");
            let (low, keyframes) = encode_noise(encoder.as_mut(), 60);
            let label = encoder.backend_label();
            assert!(high > low * 2, "{label}: {high} and then {low} bytes");
            assert_eq!(keyframes, 0, "{label}");
        }
    }
}

#[test]
fn unsupported_settings_are_refused() {
    let _guard = lock_gpu();
    let cfg = config(VideoCodecId::H264, 640, 360);
    for cfg in [
        VideoEncoderConfig {
            chroma_444: true,
            ..cfg
        },
        VideoEncoderConfig { gop_secs: 0, ..cfg },
        VideoEncoderConfig {
            bitrate_kbps: 100,
            ..cfg
        },
    ] {
        assert!(matches!(
            NativeVideoEncoder::open_hardware(cfg, None),
            Err(VideoError::InvalidConfig(_))
        ));
    }
}

/// Packets that can't be decoded don't stop playback for good: it continues at the next keyframe.
#[test]
fn decoders_recover_at_the_next_keyframe() {
    let _guard = lock_gpu();
    for codec in CODECS {
        let Some(mut encoder) = encoders(config(codec, 640, 360)).into_iter().next() else {
            continue;
        };
        let mut stream = encode(encoder.as_mut(), (640, 360), 0, 3);
        encoder.request_keyframe();
        stream.extend(encode(encoder.as_mut(), (640, 360), 3, 2));
        let encoder = encoder.backend_label();

        for open in NATIVE_DECODERS {
            let Ok(mut decoder) = open(codec) else {
                continue;
            };
            let label = decoder.backend_label();
            let mut decoded = Vec::new();
            decoder.decode(&[], 0, &mut decoded).expect("nothing to do");
            // The start of the stream is missing.
            let _ = decoder.decode(&stream[1].1.data, 0, &mut decoded);
            let _ = decoder.decode(&[0, 0, 0, 1, 0xff], 0, &mut decoded);
            assert!(decoded.is_empty(), "{label}");
            check_stream(decoder.as_mut(), &encoder, &stream[3..]);
            decoder.reset();
            check_stream(decoder.as_mut(), &encoder, &stream);
        }
    }
}

#[test]
fn probing_prefers_the_hardware_of_ffmpeg_rs() {
    let _guard = lock_gpu();
    let caps = probe_capabilities();
    for codec in CODECS {
        if NativeVideoEncoder::open_hardware(config(codec, 320, 180), None).is_ok() {
            let encoder = caps.encoders.iter().find(|e| e.codec == codec);
            assert_eq!(encoder.expect("an encoder").ffmpeg_name, "ffmpeg_rs");
        }
        if NativeVideoDecoder::open_hardware(codec).is_ok() {
            let decoder = caps.decoders.iter().find(|d| d.codec == codec);
            assert_eq!(decoder.expect("a decoder").ffmpeg_name, "ffmpeg_rs");
        }
    }
}
