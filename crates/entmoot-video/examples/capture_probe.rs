//! Captures from a real screen or window and reports what arrives, for checking a capture
//! backend by hand.
//!
//! ```text
//! cargo run -p entmoot-video --example capture_probe -- list
//! cargo run -p entmoot-video --example capture_probe -- [--fps N] [TARGET_ID] [SECONDS] [BMP_PATH]
//! ```
//!
//! `TARGET_ID` comes from `list` (Windows); omit it or pass `-` for the first monitor, or the
//! portal picker on Linux. `--fps` sets the frame rate asked of the backend (default 60); frames
//! still only arrive when the screen changes. Every size change is logged, and the last BGRA
//! frame is saved to `BMP_PATH` when given.

use std::time::{Duration, Instant};

use entmoot_video::{
    CaptureConfig, CaptureRecv, CapturedFrame, PixelFormat, VideoFrame, list_capture_targets,
    start_screen_capture,
};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut target_fps = CaptureConfig::default().target_fps;
    if let Some(i) = args.iter().position(|a| a == "--fps") {
        let value = args.get(i + 1).ok_or("--fps needs a number")?;
        target_fps = value.parse()?;
        args.drain(i..i + 2);
    }
    if args.first().map(String::as_str) == Some("list") {
        for t in list_capture_targets()? {
            println!(
                "{:<24} {:?} {}x{} pid={:?} {}",
                t.id, t.kind, t.width, t.height, t.process_id, t.name
            );
        }
        return Ok(());
    }

    let source_id = args.first().filter(|s| *s != "-").cloned();
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let bmp_path = args.get(2).cloned();

    let stream = start_screen_capture(CaptureConfig {
        source_id,
        target_fps,
        ..CaptureConfig::default()
    })
    .await?;
    let info = stream.info().clone();
    info!(
        width = info.width,
        height = info.height,
        target_fps,
        label = %info.source_label,
        pid = ?info.process_id,
        "capture started"
    );

    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let mut frames = 0u64;
    let mut size = None;
    let mut last: Option<CapturedFrame> = None;
    while Instant::now() < deadline {
        match stream.recv_frame_timeout(Duration::from_millis(100)) {
            CaptureRecv::Frame(frame) => {
                frames += 1;
                if size != Some((frame.width(), frame.height())) {
                    let cpu_frame = frame.to_cpu()?;
                    info!(
                        width = frame.width(),
                        height = frame.height(),
                        format = ?cpu_frame.format,
                        on_gpu = matches!(frame, CapturedFrame::Gpu(_)),
                        mean_luma = mean_luma(&cpu_frame),
                        at_ms = started.elapsed().as_millis() as u64,
                        "frame size"
                    );
                    size = Some((frame.width(), frame.height()));
                }
                last = Some(frame);
            }
            CaptureRecv::Timeout => {}
            CaptureRecv::Closed => {
                warn!("capture stream closed");
                break;
            }
        }
    }

    let secs = started.elapsed().as_secs_f64();
    info!(
        frames,
        fps = format!("{:.1}", frames as f64 / secs),
        dropped = stream.dropped_frames(),
        "capture finished"
    );
    if let (Some(path), Some(frame)) = (bmp_path, last.as_ref()) {
        write_bmp(&path, &*frame.to_cpu()?)?;
        info!(%path, "saved last frame");
    }
    stream.stop();
    Ok(())
}

/// Average BT.709 luma of a BGRA frame (0–255); `None` for other formats.
fn mean_luma(frame: &VideoFrame) -> Option<u32> {
    if frame.format != PixelFormat::Bgra {
        return None;
    }
    let stride = frame.strides[0];
    let mut sum = 0u64;
    for y in 0..frame.height as usize {
        let row = &frame.planes[0][y * stride..y * stride + frame.width as usize * 4];
        for px in row.as_chunks::<4>().0 {
            sum += (u64::from(px[2]) * 2126 + u64::from(px[1]) * 7152 + u64::from(px[0]) * 722)
                / 10_000;
        }
    }
    Some((sum / (u64::from(frame.width) * u64::from(frame.height)).max(1)) as u32)
}

/// Writes a BGRA frame as a 32-bit top-down BMP.
fn write_bmp(path: &str, frame: &VideoFrame) -> std::io::Result<()> {
    if frame.format != PixelFormat::Bgra {
        return Err(std::io::Error::other("only BGRA frames can be saved"));
    }
    let (w, h) = (frame.width as usize, frame.height as usize);
    let pixel_bytes = w * h * 4;
    let mut out = Vec::with_capacity(54 + pixel_bytes);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + pixel_bytes) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]);
    let stride = frame.strides[0];
    for y in 0..h {
        out.extend_from_slice(&frame.planes[0][y * stride..y * stride + w * 4]);
    }
    std::fs::write(path, out)
}
