//! Captures from a real webcam and reports what arrives, for checking a camera backend by hand.
//!
//! ```text
//! cargo run -p entmoot-video --example webcam_probe -- list
//! cargo run -p entmoot-video --example webcam_probe -- [DEVICE_ID] [SECONDS]
//! ```
//!
//! `DEVICE_ID` comes from `list`; omit it or pass `-` for the default camera. Every size or
//! format change is logged along with frame rate and drop count.

use std::time::{Duration, Instant};

use entmoot_video::{
    CaptureRecv, PixelFormat, VideoFrame, WebcamConfig, list_webcam_devices, start_webcam_capture,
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

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("list") {
        let devices = list_webcam_devices()?;
        if devices.is_empty() {
            println!("No webcam devices found.");
        } else {
            for dev in devices {
                println!("{}  {}", dev.name, dev.id);
            }
        }
        return Ok(());
    }

    let device_id = args.first().filter(|s| *s != "-").cloned();
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);

    let stream = start_webcam_capture(WebcamConfig {
        device_id,
        ..WebcamConfig::default()
    })
    .await?;
    let info = stream.info().clone();
    info!(
        width = info.width,
        height = info.height,
        label = %info.source_label,
        "webcam capture started"
    );

    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let mut frames = 0u64;
    let mut last_geom = None;
    while Instant::now() < deadline {
        match stream.recv_frame_timeout(Duration::from_millis(100)) {
            CaptureRecv::Frame(frame) => {
                frames += 1;
                let frame = frame.to_cpu()?;
                let geom = (frame.width, frame.height, frame.format);
                if last_geom != Some(geom) {
                    info!(
                        width = frame.width,
                        height = frame.height,
                        format = ?frame.format,
                        mean_luma = mean_luma(&frame),
                        at_ms = started.elapsed().as_millis() as u64,
                        "frame geometry"
                    );
                    last_geom = Some(geom);
                }
            }
            CaptureRecv::Timeout => {}
            CaptureRecv::Closed => {
                warn!("webcam capture stream closed");
                break;
            }
        }
    }

    let secs = started.elapsed().as_secs_f64();
    info!(
        frames,
        fps = format!("{:.1}", frames as f64 / secs.max(0.001)),
        dropped = stream.dropped_frames(),
        "webcam capture finished"
    );
    stream.stop();
    Ok(())
}

/// Average luma (0–255) for quick sanity verification that frames are non-blank.
fn mean_luma(frame: &VideoFrame) -> Option<u32> {
    let pixels = (u64::from(frame.width) * u64::from(frame.height)).max(1);
    match frame.format {
        PixelFormat::Nv12 | PixelFormat::Yuv420p | PixelFormat::Yuv444p => {
            let stride = frame.strides[0];
            let mut sum = 0u64;
            for y in 0..frame.height as usize {
                let row = &frame.planes[0][y * stride..y * stride + frame.width as usize];
                sum += row.iter().map(|&v| u64::from(v)).sum::<u64>();
            }
            Some((sum / pixels) as u32)
        }
        PixelFormat::Yuyv => {
            let stride = frame.strides[0];
            let mut sum = 0u64;
            for y in 0..frame.height as usize {
                let row = &frame.planes[0][y * stride..y * stride + frame.width as usize * 2];
                sum += row.iter().step_by(2).map(|&v| u64::from(v)).sum::<u64>();
            }
            Some((sum / pixels) as u32)
        }
        PixelFormat::Bgra | PixelFormat::Rgba => {
            let stride = frame.strides[0];
            let mut sum = 0u64;
            for y in 0..frame.height as usize {
                let row = &frame.planes[0][y * stride..y * stride + frame.width as usize * 4];
                for px in row.as_chunks::<4>().0 {
                    let (r, g, b) = if frame.format == PixelFormat::Bgra {
                        (u64::from(px[2]), u64::from(px[1]), u64::from(px[0]))
                    } else {
                        (u64::from(px[0]), u64::from(px[1]), u64::from(px[2]))
                    };
                    sum += (r * 2126 + g * 7152 + b * 722) / 10_000;
                }
            }
            Some((sum / pixels) as u32)
        }
    }
}
