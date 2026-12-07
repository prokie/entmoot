//! Captures stream audio from an application or the whole system and reports its level, for
//! checking per-app capture (WASAPI process loopback, PipeWire app streams) by hand.
//!
//! ```text
//! cargo run -p entmoot-audio --example app_audio_probe -- list
//! cargo run -p entmoot-audio --example app_audio_probe -- SOURCE_ID [SECONDS]
//! ```
//!
//! `SOURCE_ID` comes from `list`. Prints the RMS level and an estimated frequency (from zero
//! crossings) once a second, so a test tone shows up as a steady number.

use std::time::{Duration, Instant};

use entmoot_audio::{AudioBackend, StreamConfig, default_backend};
use tracing::info;
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let backend = default_backend();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(source_id) = args.first().filter(|s| *s != "list") else {
        for s in backend.list_app_audio_sources()? {
            println!("{:<24} pid={:?} {}", s.id, s.process_id, s.name);
        }
        return Ok(());
    };
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);

    let mut capture =
        backend.open_app_audio_capture(source_id, StreamConfig::new("Entmoot Audio Probe", 2))?;
    let channels = usize::from(capture.channels());
    // 10 ms of interleaved samples at 48 kHz.
    let mut chunk = vec![0.0f32; 480 * channels];
    let started = Instant::now();
    let mut window_start = Instant::now();
    let (mut sum_sq, mut count, mut crossings, mut prev) = (0.0f64, 0u64, 0u64, 0.0f32);

    while started.elapsed() < Duration::from_secs(seconds) {
        if !capture.try_read_frame(&mut chunk) {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        for frame in chunk.chunks_exact(channels) {
            let s = frame[0];
            sum_sq += f64::from(s) * f64::from(s);
            if (s >= 0.0) != (prev >= 0.0) {
                crossings += 1;
            }
            prev = s;
            count += 1;
        }
        if window_start.elapsed() >= Duration::from_secs(1) {
            let rms = (sum_sq / count.max(1) as f64).sqrt();
            let secs = count as f64 / 48_000.0;
            info!(
                rms = format!("{rms:.4}"),
                est_hz = format!("{:.0}", crossings as f64 / 2.0 / secs.max(1e-9)),
                seconds_of_audio = format!("{secs:.2}"),
                xruns = capture.telemetry().xruns(),
                "level"
            );
            (sum_sq, count, crossings) = (0.0, 0, 0);
            window_start = Instant::now();
        }
    }
    Ok(())
}
