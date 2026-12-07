//! Standalone screen-share encode/decode throughput & latency benchmark.
//!
//! Probes local GPU hardware encoders/decoders (NVENC / VA-API / AMF / QuickSync + software
//! fallback) and benchmarks 60 frames of synthetic 1080p60 BGRA -> encode -> decode -> NV12.
//!
//! Run with: `cargo run --release -p entmoot-video --example screen_encode_bench`

use std::time::Instant;

use entmoot_proto::media::VideoCodecId;
use entmoot_video::{
    FfmpegVideoDecoder, FfmpegVideoEncoder, VideoDecoder, VideoEncoder, VideoEncoderConfig,
    VideoFrame, probe_capabilities,
};
use tracing::info;
use tracing_subscriber::EnvFilter;

fn build_test_frame(width: u32, height: u32, idx: u32) -> VideoFrame {
    let mut frame = VideoFrame::new_bgra(width, height, u64::from(idx) * 16_666);
    let stride = frame.strides[0];
    let shift = (idx * 9) as usize;
    for y in 0..height as usize {
        let row = &mut frame.planes[0][y * stride..y * stride + width as usize * 4];
        for x in 0..width as usize {
            let px = x * 4;
            row[px] = ((x + shift) & 0xFF) as u8;
            row[px + 1] = ((y + shift) & 0xFF) as u8;
            row[px + 2] = (((x ^ y) + shift) & 0xFF) as u8;
            row[px + 3] = 255;
        }
    }
    frame
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let caps = probe_capabilities();
    info!(
        encoders = caps.encoders.len(),
        decoders = caps.decoders.len(),
        "probed local video capabilities"
    );
    for enc in &caps.encoders {
        info!(codec = ?enc.codec, backend = %enc.backend, ffmpeg = %enc.ffmpeg_name, "available encoder");
    }
    for dec in &caps.decoders {
        info!(codec = ?dec.codec, backend = %dec.backend, ffmpeg = %dec.ffmpeg_name, "available decoder");
    }

    let codec = caps
        .supported_encoder_codecs()
        .into_iter()
        .next()
        .unwrap_or(VideoCodecId::H264);
    let cfg = VideoEncoderConfig::preset_1080p60(codec);

    let mut enc = FfmpegVideoEncoder::open(cfg)?;
    let mut dec = FfmpegVideoDecoder::open(codec, true)?;
    dec.set_display_dimensions(cfg.width, cfg.height);
    info!(
        encoder = %enc.backend_label(),
        decoder = %dec.backend_label(),
        width = cfg.width,
        height = cfg.height,
        bitrate_kbps = cfg.bitrate_kbps,
        "starting 60-frame 1080p60 encode -> decode benchmark"
    );

    // Pre-build 4 cycling frames so benchmark measures encode/decode rather than pattern fill.
    let source_frames: Vec<VideoFrame> = (0..4)
        .map(|i| build_test_frame(cfg.width, cfg.height, i))
        .collect();

    let mut packets = Vec::with_capacity(64);
    let mut decoded = Vec::with_capacity(64);
    let mut total_bytes = 0usize;

    let enc_start = Instant::now();
    for i in 0..60u32 {
        let mut frame = source_frames[(i as usize) % source_frames.len()].clone();
        frame.pts_us = u64::from(i) * 16_666;
        enc.encode(&frame, &mut packets)?;
    }
    enc.flush(&mut packets)?;
    let enc_elapsed = enc_start.elapsed();

    for pkt in &packets {
        total_bytes += pkt.data.len();
    }

    let dec_start = Instant::now();
    for pkt in &packets {
        dec.decode(&pkt.data, pkt.pts_us, &mut decoded)?;
    }
    dec.flush(&mut decoded)?;
    let dec_elapsed = dec_start.elapsed();

    let enc_fps = packets.len() as f64 / enc_elapsed.as_secs_f64();
    let dec_fps = decoded.len() as f64 / dec_elapsed.as_secs_f64();
    let mbps = (total_bytes as f64 * 8.0) / 1_000_000.0;

    info!(
        frames = packets.len(),
        enc_ms = format_args!("{:.1}", enc_elapsed.as_secs_f64() * 1000.0),
        enc_fps = format_args!("{enc_fps:.1}"),
        dec_ms = format_args!("{:.1}", dec_elapsed.as_secs_f64() * 1000.0),
        dec_fps = format_args!("{dec_fps:.1}"),
        effective_mbps = format_args!("{mbps:.2}"),
        "1080p60 benchmark complete"
    );

    Ok(())
}
