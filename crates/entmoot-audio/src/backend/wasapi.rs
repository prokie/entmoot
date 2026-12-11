//! Native Windows WASAPI event-driven capture and playback backend (`48 kHz F32`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

use tracing::{info, warn};
use wasapi::{
    AudioClient, DeviceEnumerator, DeviceState, Direction, SampleType, StreamMode, WaveFormat,
    initialize_mta,
};

use crate::codec::SAMPLE_RATE;
use crate::io::{
    AudioAppSource, AudioDeviceInfo, AudioDeviceKind, AudioIoError, CaptureStream, PlaybackStream,
    SYSTEM_AUDIO_SOURCE_ID, StopHandle, StreamConfig, StreamTelemetry,
};

struct WasapiStopHandle {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    stream_name: String,
}

impl StopHandle for WasapiStopHandle {}

impl Drop for WasapiStopHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!(stream = %self.stream_name, "stopped WASAPI audio stream");
    }
}

/// Enumerates active Windows WASAPI capture (input) and render (output) audio endpoints.
pub fn list_devices() -> Result<Vec<AudioDeviceInfo>, AudioIoError> {
    initialize_mta()
        .ok()
        .map_err(|e| AudioIoError::Backend(format!("COM MTA init failed: {e}")))?;

    let enumerator = DeviceEnumerator::new()
        .map_err(|e| AudioIoError::Backend(format!("WASAPI enumerator failed: {e}")))?;
    let mut devices = Vec::new();

    for (dir, kind) in [
        (Direction::Capture, AudioDeviceKind::Input),
        (Direction::Render, AudioDeviceKind::Output),
    ] {
        let collection = enumerator
            .get_device_collection(dir)
            .map_err(|e| AudioIoError::Backend(format!("WASAPI device collection failed: {e}")))?;
        for device_res in &collection {
            let Ok(device) = device_res else {
                continue;
            };
            if !matches!(device.get_state(), Ok(DeviceState::Active)) {
                continue;
            }
            let Ok(id) = device.get_id() else {
                continue;
            };
            let name = device.get_friendlyname().unwrap_or_else(|_| id.clone());
            devices.push(AudioDeviceInfo { id, name, kind });
        }
    }

    devices.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    Ok(devices)
}

/// Endpoint ID of the current default capture or render device.
pub fn default_device_id(kind: AudioDeviceKind) -> Option<String> {
    initialize_mta().ok().ok()?;
    let direction = match kind {
        AudioDeviceKind::Input => Direction::Capture,
        AudioDeviceKind::Output => Direction::Render,
    };
    DeviceEnumerator::new()
        .ok()?
        .get_default_device(direction)
        .ok()?
        .get_id()
        .ok()
}

/// Enumerates active Windows audio playback sessions for WASAPI Process Loopback capture plus
/// a system-wide loopback option that excludes Entmoot's own process tree.
pub fn list_app_audio_sources() -> Result<Vec<AudioAppSource>, AudioIoError> {
    initialize_mta()
        .ok()
        .map_err(|e| AudioIoError::Backend(format!("COM MTA init failed: {e}")))?;

    let mut sources = vec![AudioAppSource {
        id: SYSTEM_AUDIO_SOURCE_ID.to_string(),
        name: "System Audio (excluding Entmoot)".to_string(),
        process_id: None,
    }];

    let enumerator = DeviceEnumerator::new()
        .map_err(|e| AudioIoError::Backend(format!("WASAPI enumerator failed: {e}")))?;
    let Ok(render) = enumerator.get_default_device(Direction::Render) else {
        return Ok(sources);
    };
    let Ok(mgr) = render.get_iaudiosessionmanager() else {
        return Ok(sources);
    };
    let Ok(sessions) = mgr.get_audiosessionenumerator() else {
        return Ok(sources);
    };
    let count = sessions.get_count().unwrap_or(0);
    let self_pid = std::process::id();

    let mut apps = Vec::new();
    for idx in 0..count {
        let Ok(session) = sessions.get_session(idx) else {
            continue;
        };
        let Ok(pid) = session.get_process_id() else {
            continue;
        };
        if pid == 0 || pid == self_pid {
            continue;
        }
        let id = format!("pid:{pid}");
        if apps.iter().any(|s: &AudioAppSource| s.id == id) {
            continue;
        }
        let display = session
            .get_display_name()
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Process {pid}"));
        apps.push(AudioAppSource {
            id,
            name: display,
            process_id: Some(pid),
        });
    }
    apps.sort_by(|a, b| a.name.cmp(&b.name));
    sources.extend(apps);
    Ok(sources)
}

/// Opens a Windows WASAPI Process Loopback capture stream for a specific process (`"pid:<u32>"`)
/// or system-wide desktop audio excluding Entmoot ([`SYSTEM_AUDIO_SOURCE_ID`]).
pub fn open_app_audio_capture(
    source_id: &str,
    cfg: StreamConfig,
) -> Result<CaptureStream, AudioIoError> {
    let (target_pid, include_tree) = if source_id == SYSTEM_AUDIO_SOURCE_ID {
        (std::process::id(), false)
    } else if let Some(pid_str) = source_id.strip_prefix("pid:") {
        let pid = pid_str.parse::<u32>().map_err(|_| {
            AudioIoError::Backend(format!("invalid Windows audio source id '{source_id}'"))
        })?;
        (pid, true)
    } else {
        return Err(AudioIoError::Backend(format!(
            "unsupported Windows app audio source id '{source_id}'"
        )));
    };

    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cfg.ring_capacity_samples());
    let telemetry = Arc::new(StreamTelemetry::default());
    let cb_telemetry = Arc::clone(&telemetry);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let loop_stop = Arc::clone(&stop_flag);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let stream_name = cfg.stream_name.clone();
    let channels = cfg.channels;

    let thread = thread::Builder::new()
        .name(format!("wasapi-loopback-{}", cfg.stream_name))
        .spawn(move || {
            run_process_loopback_loop(
                cfg,
                target_pid,
                include_tree,
                producer,
                cb_telemetry,
                loop_stop,
                ready_tx,
            );
        })
        .map_err(|e| {
            AudioIoError::Backend(format!("failed to spawn WASAPI loopback thread: {e}"))
        })?;

    ready_rx
        .recv()
        .map_err(|_| AudioIoError::Backend("WASAPI loopback thread exited before ready".into()))?
        .map_err(AudioIoError::Backend)?;

    info!(
        stream = %stream_name,
        target_pid,
        include_tree,
        channels,
        sample_rate = SAMPLE_RATE,
        "opened WASAPI process loopback capture stream"
    );

    Ok(CaptureStream::new(
        consumer,
        channels,
        telemetry,
        Box::new(WasapiStopHandle {
            stop_flag,
            thread: Some(thread),
            stream_name,
        }),
    ))
}

/// Opens a native Windows WASAPI event-driven 48 kHz `f32` capture stream.
pub fn open_capture(cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cfg.ring_capacity_samples());
    let telemetry = Arc::new(StreamTelemetry::default());
    let cb_telemetry = Arc::clone(&telemetry);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let loop_stop = Arc::clone(&stop_flag);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let stream_name = cfg.stream_name.clone();
    let channels = cfg.channels;

    let thread = thread::Builder::new()
        .name(format!("wasapi-cap-{}", cfg.stream_name))
        .spawn(move || {
            run_capture_loop(cfg, producer, cb_telemetry, loop_stop, ready_tx);
        })
        .map_err(|e| {
            AudioIoError::Backend(format!("failed to spawn WASAPI capture thread: {e}"))
        })?;

    ready_rx
        .recv()
        .map_err(|_| AudioIoError::Backend("WASAPI capture thread exited before ready".into()))?
        .map_err(AudioIoError::Backend)?;

    info!(stream = %stream_name, channels, sample_rate = SAMPLE_RATE, "opened WASAPI capture stream");

    Ok(CaptureStream::new(
        consumer,
        channels,
        telemetry,
        Box::new(WasapiStopHandle {
            stop_flag,
            thread: Some(thread),
            stream_name,
        }),
    ))
}

/// Opens a native Windows WASAPI event-driven 48 kHz `f32` playback stream.
pub fn open_playback(cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cfg.ring_capacity_samples());
    let telemetry = Arc::new(StreamTelemetry::default());
    let cb_telemetry = Arc::clone(&telemetry);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let loop_stop = Arc::clone(&stop_flag);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

    let stream_name = cfg.stream_name.clone();
    let channels = cfg.channels;

    let thread = thread::Builder::new()
        .name(format!("wasapi-play-{}", cfg.stream_name))
        .spawn(move || {
            run_playback_loop(cfg, consumer, cb_telemetry, loop_stop, ready_tx);
        })
        .map_err(|e| {
            AudioIoError::Backend(format!("failed to spawn WASAPI playback thread: {e}"))
        })?;

    ready_rx
        .recv()
        .map_err(|_| AudioIoError::Backend("WASAPI playback thread exited before ready".into()))?
        .map_err(AudioIoError::Backend)?;

    info!(stream = %stream_name, channels, sample_rate = SAMPLE_RATE, "opened WASAPI playback stream");

    Ok(PlaybackStream::new(
        producer,
        channels,
        telemetry,
        Box::new(WasapiStopHandle {
            stop_flag,
            thread: Some(thread),
            stream_name,
        }),
    ))
}

fn run_capture_loop(
    cfg: StreamConfig,
    mut producer: rtrb::Producer<f32>,
    telemetry: Arc<StreamTelemetry>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(e) = initialize_mta().ok() {
        let _ = ready_tx.send(Err(format!("COM MTA init failed: {e}")));
        return;
    }

    let setup = (|| -> Result<_, String> {
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;
        let device = match &cfg.device_id {
            Some(id) => enumerator.get_device(id).map_err(|e| e.to_string())?,
            None => enumerator
                .get_default_device(Direction::Capture)
                .map_err(|e| e.to_string())?,
        };
        let mut audio_client = device.get_iaudioclient().map_err(|e| e.to_string())?;
        let desired = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            SAMPLE_RATE as usize,
            usize::from(cfg.channels),
            None,
        );
        let (_def_time, min_time) = audio_client
            .get_device_period()
            .map_err(|e| e.to_string())?;
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: min_time,
        };
        audio_client
            .initialize_client(&desired, Direction::Capture, mode, None)
            .map_err(|e| e.to_string())?;
        let h_event = audio_client
            .set_get_eventhandle()
            .map_err(|e| e.to_string())?;
        let buf_frames = audio_client.get_buffer_size().map_err(|e| e.to_string())? as usize;
        let capture_client = audio_client
            .get_audiocaptureclient()
            .map_err(|e| e.to_string())?;
        audio_client.start_stream().map_err(|e| e.to_string())?;
        Ok((audio_client, capture_client, h_event, buf_frames))
    })();

    let (audio_client, capture_client, h_event, buf_frames) = match setup {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let channels = usize::from(cfg.channels);
    let block_align = channels * 4;
    let mut byte_queue: VecDeque<u8> = VecDeque::with_capacity(buf_frames * block_align * 4);

    while !stop_flag.load(Ordering::Relaxed) {
        if let Err(e) = capture_client.read_from_device_to_deque(&mut byte_queue) {
            // Usually AUDCLNT_E_DEVICE_INVALIDATED: the device was unplugged or disabled. Ending
            // the thread lets the caller see the stream as disconnected and reopen it.
            warn!(stream = %cfg.stream_name, error = %e, "WASAPI capture stream failed");
            break;
        }

        let avail_samples = byte_queue.len() / 4;
        if avail_samples > 0 {
            // Whole frames only: dropping part of one would swap left and right from then on.
            let to_push = avail_samples.min(producer.slots()) / channels * channels;
            if to_push < avail_samples {
                telemetry.record_xrun();
            }
            for _ in 0..to_push {
                let b0 = byte_queue.pop_front().unwrap_or(0);
                let b1 = byte_queue.pop_front().unwrap_or(0);
                let b2 = byte_queue.pop_front().unwrap_or(0);
                let b3 = byte_queue.pop_front().unwrap_or(0);
                let _ = producer.push(f32::from_le_bytes([b0, b1, b2, b3]));
            }
            byte_queue.drain(..(avail_samples - to_push) * 4);
        }

        let _ = h_event.wait_for_event(50);
    }

    let _ = audio_client.stop_stream();
}

fn run_process_loopback_loop(
    cfg: StreamConfig,
    target_pid: u32,
    include_tree: bool,
    mut producer: rtrb::Producer<f32>,
    telemetry: Arc<StreamTelemetry>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(e) = initialize_mta().ok() {
        let _ = ready_tx.send(Err(format!("COM MTA init failed: {e}")));
        return;
    }

    let setup = (|| -> Result<_, String> {
        let mut audio_client =
            AudioClient::new_application_loopback_client(target_pid, include_tree)
                .map_err(|e| e.to_string())?;
        let desired = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            SAMPLE_RATE as usize,
            usize::from(cfg.channels),
            None,
        );
        // Process loopback clients do not support `get_device_period` or reliable `get_buffer_size`.
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 200_000,
        };
        audio_client
            .initialize_client(&desired, Direction::Capture, mode, None)
            .map_err(|e| e.to_string())?;
        let h_event = audio_client
            .set_get_eventhandle()
            .map_err(|e| e.to_string())?;
        let capture_client = audio_client
            .get_audiocaptureclient()
            .map_err(|e| e.to_string())?;
        audio_client.start_stream().map_err(|e| e.to_string())?;
        Ok((audio_client, capture_client, h_event))
    })();

    let (audio_client, capture_client, h_event) = match setup {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let channels = usize::from(cfg.channels);
    let block_align = channels * 4;
    let mut byte_queue: VecDeque<u8> = VecDeque::with_capacity(960 * 8 * block_align);

    while !stop_flag.load(Ordering::Relaxed) {
        if capture_client
            .read_from_device_to_deque(&mut byte_queue)
            .is_err()
        {
            break;
        }

        let avail_samples = byte_queue.len() / 4;
        if avail_samples > 0 {
            // Whole frames only: dropping part of one would swap left and right from then on.
            let to_push = avail_samples.min(producer.slots()) / channels * channels;
            if to_push < avail_samples {
                telemetry.record_xrun();
            }
            for _ in 0..to_push {
                let b0 = byte_queue.pop_front().unwrap_or(0);
                let b1 = byte_queue.pop_front().unwrap_or(0);
                let b2 = byte_queue.pop_front().unwrap_or(0);
                let b3 = byte_queue.pop_front().unwrap_or(0);
                let _ = producer.push(f32::from_le_bytes([b0, b1, b2, b3]));
            }
            byte_queue.drain(..(avail_samples - to_push) * 4);
        }

        let _ = h_event.wait_for_event(50);
    }

    let _ = audio_client.stop_stream();
}

fn run_playback_loop(
    cfg: StreamConfig,
    mut consumer: rtrb::Consumer<f32>,
    telemetry: Arc<StreamTelemetry>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    if let Err(e) = initialize_mta().ok() {
        let _ = ready_tx.send(Err(format!("COM MTA init failed: {e}")));
        return;
    }

    let setup = (|| -> Result<_, String> {
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;
        let device = match &cfg.device_id {
            Some(id) => enumerator.get_device(id).map_err(|e| e.to_string())?,
            None => enumerator
                .get_default_device(Direction::Render)
                .map_err(|e| e.to_string())?,
        };
        let mut audio_client = device.get_iaudioclient().map_err(|e| e.to_string())?;
        let desired = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            SAMPLE_RATE as usize,
            usize::from(cfg.channels),
            None,
        );
        let (def_time, _min_time) = audio_client
            .get_device_period()
            .map_err(|e| e.to_string())?;
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: def_time,
        };
        audio_client
            .initialize_client(&desired, Direction::Render, mode, None)
            .map_err(|e| e.to_string())?;
        let h_event = audio_client
            .set_get_eventhandle()
            .map_err(|e| e.to_string())?;
        let buf_frames = audio_client.get_buffer_size().map_err(|e| e.to_string())? as usize;
        let render_client = audio_client
            .get_audiorenderclient()
            .map_err(|e| e.to_string())?;

        // Pre-fill silence before starting stream per Microsoft CoreAudio guidelines.
        let block_align = usize::from(cfg.channels) * 4;
        let scratch = vec![0u8; buf_frames * block_align];
        let initial_frames = audio_client
            .get_available_space_in_frames()
            .map_err(|e| e.to_string())? as usize;
        if initial_frames > 0 {
            render_client
                .write_to_device(&scratch[..initial_frames * block_align], None)
                .map_err(|e| e.to_string())?;
        }

        audio_client.start_stream().map_err(|e| e.to_string())?;
        Ok((audio_client, render_client, h_event, scratch))
    })();

    let (audio_client, render_client, h_event, mut scratch) = match setup {
        Ok(v) => {
            let _ = ready_tx.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let channels = usize::from(cfg.channels);
    let block_align = channels * 4;

    while !stop_flag.load(Ordering::Relaxed) {
        let _ = h_event.wait_for_event(50);
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        let avail_frames = match audio_client.get_available_space_in_frames() {
            Ok(n) => n as usize,
            Err(e) => {
                warn!(stream = %cfg.stream_name, error = %e, "WASAPI playback stream failed");
                break;
            }
        };
        let max_frames = scratch.len() / block_align;
        let frames_to_write = avail_frames.min(max_frames);
        if frames_to_write == 0 {
            continue;
        }

        let total_bytes = frames_to_write * block_align;
        let needed_samples = frames_to_write * channels;
        let available = consumer.slots();
        let to_read = needed_samples.min(available) / channels * channels;
        if to_read < needed_samples {
            telemetry.record_xrun();
        }

        let mut byte_idx = 0usize;
        if to_read > 0
            && let Ok(chunk) = consumer.read_chunk(to_read)
        {
            let (first, second) = chunk.as_slices();
            for &s in first.iter().chain(second.iter()) {
                scratch[byte_idx..byte_idx + 4].copy_from_slice(&s.to_le_bytes());
                byte_idx += 4;
            }
            chunk.commit_all();
        }
        if byte_idx < total_bytes {
            scratch[byte_idx..total_bytes].fill(0);
        }

        if let Err(e) = render_client.write_to_device(&scratch[..total_bytes], None) {
            warn!(stream = %cfg.stream_name, error = %e, "WASAPI playback stream failed");
            break;
        }
    }

    let _ = audio_client.stop_stream();
}
