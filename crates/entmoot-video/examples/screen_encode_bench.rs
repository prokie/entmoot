//! Standalone screen-share encode/decode throughput & latency benchmark.
//!
//! Probes local GPU hardware encoders/decoders (NVENC / VA-API / AMF / QuickSync + software
//! fallback) and benchmarks 60 frames of synthetic 60 fps BGRA -> encode -> decode -> NV12,
//! with the average time per encode stage (CPU color conversion, GPU upload, encode).
//!
//! Run with:
//! `cargo run --release -p entmoot-video --example screen_encode_bench [WIDTHxHEIGHT] [CAPTURExSIZE]`
//! (default `1920x1080`). With a capture size, frames of that size are scaled to the encode size,
//! as when a 1440p screen is shared at 1080p.
//!
//! To measure a real share of the first monitor at 60 fps, CPU use included, run
//! `... --example screen_encode_bench -- --live [SECONDS] [MAX_HEIGHT] [h264|hevc|av1]`
//! with something moving on the screen (`MAX_HEIGHT` 0 keeps the monitor's size). On Windows,
//! compare with `ENTMOOT_VIDEO_ZERO_COPY=0`, which takes the frames through the CPU.

use std::time::{Duration, Instant};

use entmoot_proto::media::VideoCodecId;
use entmoot_video::{
    CaptureConfig, CaptureRecv, EncodeStageTimes, FfmpegVideoDecoder, FfmpegVideoEncoder,
    VideoDecoder, VideoEncoder, VideoEncoderConfig, VideoFrame, probe_capabilities,
    start_screen_capture,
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

/// CPU time this process has used so far on all threads.
#[cfg(target_os = "windows")]
fn process_cpu_time() -> Option<Duration> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: The pseudo handle of this process is always valid, as are the out-pointers.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .ok()?;
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Some(Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

/// CPU time this process has used so far on all threads.
#[cfg(not(target_os = "windows"))]
fn process_cpu_time() -> Option<Duration> {
    None
}

/// Captures the first monitor and encodes it at 60 fps, paced like a share in the client.
async fn run_live(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let seconds: u64 = args.first().map_or(Ok(8), |s| s.parse())?;
    let max_height: u32 = args.get(1).map_or(Ok(0), |s| s.parse())?;
    let codec = match args.get(2).map(String::as_str) {
        None | Some("av1") => VideoCodecId::Av1,
        Some("hevc") => VideoCodecId::Hevc,
        Some("h264") => VideoCodecId::H264,
        Some(other) => return Err(format!("unknown codec {other}").into()),
    };

    let stream = start_screen_capture(CaptureConfig::default()).await?;
    let (capture_w, capture_h) = (stream.info().width, stream.info().height);
    let mut cfg = VideoEncoderConfig::preset_1440p60(codec);
    (cfg.width, cfg.height) = if max_height == 0 || max_height >= capture_h {
        (capture_w, capture_h)
    } else {
        ((capture_w * max_height / capture_h) & !1, max_height & !1)
    };
    let mut enc = FfmpegVideoEncoder::open_with_device(cfg, stream.gpu_device().cloned())?;

    let interval = Duration::from_secs(1) / cfg.fps_num;
    let early = interval / 4;
    let mut due = Instant::now();
    let mut pending = None;
    let mut packets = Vec::new();
    let mut stage_sum = EncodeStageTimes::default();
    let (mut received, mut encoded, mut bytes) = (0u64, 0u32, 0usize);
    let started = Instant::now();
    let cpu_before = process_cpu_time();
    while started.elapsed() < Duration::from_secs(seconds) {
        let wait = match pending {
            Some(_) => due.saturating_duration_since(Instant::now() + early),
            None => interval,
        };
        match stream.recv_frame_timeout(wait.min(interval)) {
            CaptureRecv::Frame(frame) => {
                received += 1;
                pending = Some(frame);
            }
            CaptureRecv::Timeout => {}
            CaptureRecv::Closed => break,
        }
        let now = Instant::now();
        if now + early < due {
            continue;
        }
        let Some(frame) = pending.take() else {
            continue;
        };
        enc.encode_captured(&frame, &mut packets)?;
        bytes += packets.drain(..).map(|p| p.data.len()).sum::<usize>();
        let t = enc.last_stage_times();
        stage_sum.convert += t.convert;
        stage_sum.upload += t.upload;
        stage_sum.encode += t.encode;
        encoded += 1;
        due = (due + interval).max(now + interval - early);
    }
    let secs = started.elapsed().as_secs_f64();
    let cpu = process_cpu_time()
        .zip(cpu_before)
        .map(|(after, before)| after - before);

    let per_frame = |d: Duration| d.as_secs_f64() * 1000.0 / f64::from(encoded.max(1));
    info!(
        encoder = %enc.backend_label(),
        capture = %format_args!("{capture_w}x{capture_h}"),
        encode = %format_args!("{}x{}", cfg.width, cfg.height),
        captured = received + stream.dropped_frames(),
        encoded,
        fps = %format_args!("{:.1}", f64::from(encoded) / secs),
        mbps = %format_args!("{:.1}", bytes as f64 * 8e-6 / secs),
        "live share finished"
    );
    info!(
        convert_ms = %format_args!("{:.2}", per_frame(stage_sum.convert)),
        upload_ms = %format_args!("{:.2}", per_frame(stage_sum.upload)),
        encode_ms = %format_args!("{:.2}", per_frame(stage_sum.encode)),
        cpu_ms = cpu.map(|cpu| format!("{:.2}", per_frame(cpu))),
        cpu_core_percent = cpu.map(|cpu| format!("{:.1}", cpu.as_secs_f64() / secs * 100.0)),
        "average per encoded frame"
    );
    stream.stop();
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--live") {
        return run_live(&args[1..]).await;
    }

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
    let parse_size = |size: &str| -> Result<(u32, u32), Box<dyn std::error::Error>> {
        let (w, h) = size
            .split_once('x')
            .ok_or("size must look like 2560x1440")?;
        Ok((w.parse()?, h.parse()?))
    };
    let mut cfg = VideoEncoderConfig::preset_1080p60(codec);
    if let Some(size) = args.first() {
        let (w, h) = parse_size(size)?;
        // Same bits per pixel as the 1080p preset.
        let pixels_ratio = f64::from(w * h) / f64::from(cfg.width * cfg.height);
        cfg.bitrate_kbps = (f64::from(cfg.bitrate_kbps) * pixels_ratio) as u32;
        (cfg.width, cfg.height) = (w, h);
    }

    let (capture_w, capture_h) = match args.get(1) {
        Some(size) => parse_size(size)?,
        None => (cfg.width, cfg.height),
    };

    let mut enc = FfmpegVideoEncoder::open(cfg)?;
    let mut dec = FfmpegVideoDecoder::open(codec, true)?;
    dec.set_display_dimensions(cfg.width, cfg.height);
    info!(
        encoder = %enc.backend_label(),
        decoder = %dec.backend_label(),
        width = cfg.width,
        height = cfg.height,
        capture_width = capture_w,
        capture_height = capture_h,
        bitrate_kbps = cfg.bitrate_kbps,
        "starting 60-frame 60 fps encode -> decode benchmark"
    );

    // Pre-build 4 cycling frames so benchmark measures encode/decode rather than pattern fill.
    let source_frames: Vec<VideoFrame> = (0..4)
        .map(|i| build_test_frame(capture_w, capture_h, i))
        .collect();

    let mut packets = Vec::with_capacity(64);
    let mut decoded = Vec::with_capacity(64);
    let mut total_bytes = 0usize;

    let mut stage_sum = EncodeStageTimes::default();
    let enc_start = Instant::now();
    for i in 0..60u32 {
        let mut frame = source_frames[(i as usize) % source_frames.len()].clone();
        frame.pts_us = u64::from(i) * 16_666;
        enc.encode(&frame, &mut packets)?;
        let t = enc.last_stage_times();
        stage_sum.convert += t.convert;
        stage_sum.upload += t.upload;
        stage_sum.encode += t.encode;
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
        "benchmark complete"
    );
    let avg_ms = |d: Duration| format!("{:.2}", d.as_secs_f64() * 1000.0 / 60.0);
    info!(
        convert_ms = %avg_ms(stage_sum.convert),
        upload_ms = %avg_ms(stage_sum.upload),
        encode_ms = %avg_ms(stage_sum.encode),
        budget_ms = "16.67",
        "average encode stage times per frame"
    );

    Ok(())
}
