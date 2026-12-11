//! Native Linux PipeWire capture and playback backend (`48 kHz F32LE`, low-latency 10 ms quantum).

use std::cell::{Cell, RefCell};
use std::io::Cursor;
use std::mem::size_of;
use std::rc::Rc;
use std::sync::{Arc, Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{Object, Pod, Value};
use spa::utils::{Direction, SpaTypes};
use tracing::{error, info, warn};

use crate::codec::SAMPLE_RATE;
use crate::io::{
    AudioAppSource, AudioDeviceInfo, AudioDeviceKind, AudioIoError, CaptureStream, PlaybackStream,
    SYSTEM_AUDIO_SOURCE_ID, StopHandle, StreamConfig, StreamTelemetry,
};

static PW_INIT: Once = Once::new();

fn ensure_pw_init() {
    PW_INIT.call_once(|| {
        pw::init();
    });
}

enum PwCommand {
    Quit,
}

struct PipeWireStopHandle {
    cmd_tx: pw::channel::Sender<PwCommand>,
    thread: Option<JoinHandle<()>>,
    stream_name: String,
}

impl StopHandle for PipeWireStopHandle {}

impl Drop for PipeWireStopHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(PwCommand::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!(stream = %self.stream_name, "stopped PipeWire audio stream");
    }
}

/// Enumerates active PipeWire `Audio/Source` (input) and `Audio/Sink` (output) nodes via a
/// single synchronous registry roundtrip, using stable `node.name` values as device IDs.
pub fn list_devices() -> Result<Vec<AudioDeviceInfo>, AudioIoError> {
    run_enumeration("pw-enum-devices", enumerate_pipewire_nodes)
}

/// Longest wait for a PipeWire enumeration, which normally takes milliseconds. A daemon that
/// stops answering would otherwise block the caller, and the client actor awaiting it, forever.
const ENUMERATION_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs `enumerate` on a short-lived thread (`MainLoopRc` is `!Send`) and waits for it at most
/// [`ENUMERATION_TIMEOUT`]. A thread that times out is left behind to finish on its own.
fn run_enumeration<T: Send + 'static>(
    thread_name: &str,
    enumerate: fn() -> Result<T, AudioIoError>,
) -> Result<T, AudioIoError> {
    ensure_pw_init();

    let (result_tx, result_rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let _ = result_tx.send(enumerate());
        })
        .map_err(|e| {
            AudioIoError::Backend(format!("failed to spawn PipeWire enumeration thread: {e}"))
        })?;

    match result_rx.recv_timeout(ENUMERATION_TIMEOUT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!(thread = thread_name, "PipeWire enumeration timed out");
            Err(AudioIoError::Backend(
                "PipeWire enumeration timed out".into(),
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(AudioIoError::Backend(
            "PipeWire enumeration thread panicked".into(),
        )),
    }
}

/// Runs `mainloop` until the daemon answers a `core.sync`, by which time every registry global
/// announced before it has been delivered. Fails instead of waiting forever when the connection
/// is lost (e.g. the daemon restarted).
fn wait_for_roundtrip(
    core: &pw::core::CoreRc,
    mainloop: &pw::main_loop::MainLoopRc,
) -> Result<(), AudioIoError> {
    let done = Rc::new(Cell::new(false));
    let failed = Rc::new(Cell::new(false));

    let pending = core
        .sync(0)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire core.sync failed: {e}")))?;

    let (done_flag, done_loop) = (Rc::clone(&done), mainloop.clone());
    let (failed_flag, failed_loop) = (Rc::clone(&failed), mainloop.clone());
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                done_flag.set(true);
                done_loop.quit();
            }
        })
        .error(move |id, _seq, res, message| {
            if id == pw::core::PW_ID_CORE {
                warn!(
                    res,
                    message, "lost the PipeWire connection during enumeration"
                );
                failed_flag.set(true);
                failed_loop.quit();
            }
        })
        .register();

    while !done.get() && !failed.get() {
        mainloop.run();
    }
    if failed.get() {
        return Err(AudioIoError::Backend(
            "lost the PipeWire connection during enumeration".into(),
        ));
    }
    Ok(())
}

fn enumerate_pipewire_nodes() -> Result<Vec<AudioDeviceInfo>, AudioIoError> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire daemon connect failed: {e}")))?;
    let registry = core
        .get_registry()
        .map_err(|e| AudioIoError::Backend(format!("PipeWire get_registry failed: {e}")))?;

    let devices: Rc<RefCell<Vec<AudioDeviceInfo>>> = Rc::new(RefCell::new(Vec::new()));

    let devices_clone = Rc::clone(&devices);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            let kind = match props.get("media.class") {
                Some("Audio/Source") => AudioDeviceKind::Input,
                Some("Audio/Sink") => AudioDeviceKind::Output,
                _ => return,
            };
            let Some(node_name) = props.get("node.name") else {
                return;
            };
            let display_name = props
                .get("node.description")
                .or_else(|| props.get("node.nick"))
                .unwrap_or(node_name);

            let mut list = devices_clone.borrow_mut();
            if !list.iter().any(|d| d.id == node_name && d.kind == kind) {
                list.push(AudioDeviceInfo {
                    id: node_name.to_string(),
                    name: display_name.to_string(),
                    kind,
                });
            }
        })
        .register();

    wait_for_roundtrip(&core, &mainloop)?;

    let mut result = devices.borrow().clone();
    result.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    Ok(result)
}

/// Enumerates running PipeWire application audio output streams (`Stream/Output/Audio`),
/// excluding Entmoot's own playback streams.
///
/// No [`SYSTEM_AUDIO_SOURCE_ID`] entry is offered on Linux: a sink monitor would also capture
/// Entmoot's voice playback and echo the call back to viewers.
pub fn list_app_audio_sources() -> Result<Vec<AudioAppSource>, AudioIoError> {
    run_enumeration("pw-enum-app-audio", enumerate_pipewire_app_streams)
}

fn enumerate_pipewire_app_streams() -> Result<Vec<AudioAppSource>, AudioIoError> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| AudioIoError::Backend(format!("PipeWire daemon connect failed: {e}")))?;
    let registry = core
        .get_registry()
        .map_err(|e| AudioIoError::Backend(format!("PipeWire get_registry failed: {e}")))?;

    let sources: Rc<RefCell<Vec<AudioAppSource>>> = Rc::new(RefCell::new(Vec::new()));
    let self_pid = std::process::id();

    let sources_clone = Rc::clone(&sources);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            if props.get("media.class") != Some("Stream/Output/Audio") {
                return;
            }
            let pid = props
                .get("application.process.id")
                .and_then(|s| s.parse::<u32>().ok());
            if pid == Some(self_pid) || props.get("application.name") == Some("Entmoot") {
                return;
            }
            let Some(target_id) = props
                .get("object.serial")
                .or_else(|| props.get("node.name"))
            else {
                return;
            };
            let app_name = props
                .get("application.name")
                .or_else(|| props.get("node.description"))
                .or_else(|| props.get("node.name"))
                .unwrap_or(target_id);
            let media_name = props.get("media.name").filter(|m| !m.is_empty());
            let label = match media_name {
                Some(media) if media != app_name => format!("{app_name} — {media}"),
                _ => app_name.to_string(),
            };

            let mut list = sources_clone.borrow_mut();
            if !list.iter().any(|s| s.id == target_id) {
                list.push(AudioAppSource {
                    id: target_id.to_string(),
                    name: label,
                    process_id: pid,
                });
            }
        })
        .register();

    wait_for_roundtrip(&core, &mainloop)?;

    let mut result = sources.borrow().clone();
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}

enum PipeWireCaptureMode {
    Microphone,
    AppStream(String),
}

/// Opens a native PipeWire 48 kHz `F32LE` capture stream connected to the default or target source.
pub fn open_capture(cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
    open_capture_with_mode(cfg, PipeWireCaptureMode::Microphone)
}

/// Opens a native PipeWire 48 kHz `F32LE` capture stream tapping a specific running application's
/// output node.
///
/// [`SYSTEM_AUDIO_SOURCE_ID`] is refused on Linux because the default sink monitor would include
/// Entmoot's own voice playback.
pub fn open_app_audio_capture(
    source_id: &str,
    cfg: StreamConfig,
) -> Result<CaptureStream, AudioIoError> {
    if source_id == SYSTEM_AUDIO_SOURCE_ID {
        warn!("refused Linux system audio capture: it would include Entmoot's own voice playback");
        return Err(AudioIoError::Backend(
            "System audio capture is not available on Linux yet (it would echo the voice call); \
             pick an application instead"
                .into(),
        ));
    }
    open_capture_with_mode(cfg, PipeWireCaptureMode::AppStream(source_id.to_string()))
}

fn open_capture_with_mode(
    cfg: StreamConfig,
    mode: PipeWireCaptureMode,
) -> Result<CaptureStream, AudioIoError> {
    ensure_pw_init();

    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cfg.ring_capacity_samples());
    let telemetry = Arc::new(StreamTelemetry::default());
    let cb_telemetry = Arc::clone(&telemetry);

    let (ready_tx, ready_rx) =
        mpsc::sync_channel::<Result<pw::channel::Sender<PwCommand>, String>>(1);
    let stream_name = cfg.stream_name.clone();
    let channels = cfg.channels;

    let thread = thread::Builder::new()
        .name(format!("pw-cap-{}", cfg.stream_name))
        .spawn(move || {
            run_capture_loop(cfg, mode, producer, cb_telemetry, ready_tx);
        })
        .map_err(|e| {
            AudioIoError::Backend(format!("failed to spawn PipeWire capture thread: {e}"))
        })?;

    let cmd_tx = ready_rx
        .recv()
        .map_err(|_| AudioIoError::Backend("PipeWire capture thread exited before ready".into()))?
        .map_err(AudioIoError::Backend)?;

    info!(stream = %stream_name, channels, sample_rate = SAMPLE_RATE, "opened PipeWire capture stream");

    Ok(CaptureStream::new(
        consumer,
        channels,
        telemetry,
        Box::new(PipeWireStopHandle {
            cmd_tx,
            thread: Some(thread),
            stream_name,
        }),
    ))
}

/// Opens a native PipeWire 48 kHz `F32LE` playback stream connected to the default or target sink.
pub fn open_playback(cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
    ensure_pw_init();

    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cfg.ring_capacity_samples());
    let telemetry = Arc::new(StreamTelemetry::default());
    let cb_telemetry = Arc::clone(&telemetry);

    let (ready_tx, ready_rx) =
        mpsc::sync_channel::<Result<pw::channel::Sender<PwCommand>, String>>(1);
    let stream_name = cfg.stream_name.clone();
    let channels = cfg.channels;

    let thread = thread::Builder::new()
        .name(format!("pw-play-{}", cfg.stream_name))
        .spawn(move || {
            run_playback_loop(cfg, consumer, cb_telemetry, ready_tx);
        })
        .map_err(|e| {
            AudioIoError::Backend(format!("failed to spawn PipeWire playback thread: {e}"))
        })?;

    let cmd_tx = ready_rx
        .recv()
        .map_err(|_| AudioIoError::Backend("PipeWire playback thread exited before ready".into()))?
        .map_err(AudioIoError::Backend)?;

    info!(stream = %stream_name, channels, sample_rate = SAMPLE_RATE, "opened PipeWire playback stream");

    Ok(PlaybackStream::new(
        producer,
        channels,
        telemetry,
        Box::new(PipeWireStopHandle {
            cmd_tx,
            thread: Some(thread),
            stream_name,
        }),
    ))
}

/// Quits `mainloop` when the connection to the PipeWire daemon fails (e.g. it restarted).
///
/// Ending the stream's thread drops its end of the ring buffer, which the caller sees as
/// [`CaptureStream::is_disconnected`] or [`PlaybackStream::is_disconnected`] and can reopen.
fn quit_on_core_error(
    core: &pw::core::CoreRc,
    mainloop: &pw::main_loop::MainLoopRc,
    stream_name: &str,
) -> pw::core::Listener {
    let mainloop = mainloop.clone();
    let stream_name = stream_name.to_string();
    core.add_listener_local()
        .error(move |id, _seq, res, message| {
            if id == pw::core::PW_ID_CORE {
                warn!(stream = %stream_name, res, message, "lost the PipeWire connection");
                mainloop.quit();
            }
        })
        .register()
}

/// A `state_changed` callback that quits `mainloop` when the stream fails or is disconnected,
/// like [`quit_on_core_error`]. A stream whose device is unplugged doesn't fail: the session
/// manager moves it to another device.
fn quit_on_stream_failure<D>(
    mainloop: &pw::main_loop::MainLoopRc,
    stream_name: &str,
) -> impl FnMut(&pw::stream::Stream, &mut D, pw::stream::StreamState, pw::stream::StreamState) + 'static
{
    let mainloop = mainloop.clone();
    let stream_name = stream_name.to_string();
    move |_stream, _state, _old, new| match new {
        pw::stream::StreamState::Error(error) => {
            warn!(stream = %stream_name, %error, "PipeWire stream failed");
            mainloop.quit();
        }
        pw::stream::StreamState::Unconnected => {
            warn!(stream = %stream_name, "PipeWire stream was disconnected");
            mainloop.quit();
        }
        _ => {}
    }
}

fn run_capture_loop(
    cfg: StreamConfig,
    mode: PipeWireCaptureMode,
    producer: rtrb::Producer<f32>,
    telemetry: Arc<StreamTelemetry>,
    ready_tx: mpsc::SyncSender<Result<pw::channel::Sender<PwCommand>, String>>,
) {
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoop init failed: {e}")));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire Context init failed: {e}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire daemon connect failed: {e}")));
            return;
        }
    };

    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCommand>();
    let quit_loop = mainloop.clone();
    let _cmd_attach = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCommand::Quit => quit_loop.quit(),
    });
    let _core_listener = quit_on_core_error(&core, &mainloop, &cfg.stream_name);

    let media_role = match mode {
        PipeWireCaptureMode::Microphone => "Communication",
        PipeWireCaptureMode::AppStream(_) => "Screen",
    };

    let mut props = properties! {
        *pw::keys::APP_NAME => "Entmoot",
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => media_role,
        *pw::keys::NODE_LATENCY => "480/48000",
        *pw::keys::AUDIO_CHANNELS => cfg.channels.to_string(),
    };
    match &mode {
        PipeWireCaptureMode::Microphone => {
            if let Some(target) = &cfg.device_id {
                props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
            }
        }
        PipeWireCaptureMode::AppStream(target) => {
            props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
            // Prevent WirePlumber from silently falling back to the user's microphone if the
            // captured game/app exits mid-stream.
            props.insert(*pw::keys::NODE_DONT_RECONNECT, "true");
        }
    }

    let stream = match pw::stream::StreamBox::new(&core, &cfg.stream_name, props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire capture Stream::new failed: {e}")));
            return;
        }
    };

    struct CaptureState {
        producer: rtrb::Producer<f32>,
        telemetry: Arc<StreamTelemetry>,
        channels: usize,
    }

    let listener = match stream
        .add_local_listener_with_user_data(CaptureState {
            producer,
            telemetry,
            channels: usize::from(cfg.channels),
        })
        .state_changed(quit_on_stream_failure(&mainloop, &cfg.stream_name))
        .process(|stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let chunk_offset = data.chunk().offset() as usize;
            let chunk_size = data.chunk().size() as usize;
            let Some(raw) = data.data() else {
                return;
            };
            if chunk_offset.saturating_add(chunk_size) > raw.len() {
                return;
            }
            let bytes = &raw[chunk_offset..chunk_offset + chunk_size];
            let sample_count = bytes.len() / size_of::<f32>();
            if sample_count == 0 {
                return;
            }

            // Whole frames only: dropping part of one would swap left and right from then on.
            let to_write =
                sample_count.min(state.producer.slots()) / state.channels * state.channels;
            if to_write < sample_count {
                state.telemetry.record_xrun();
            }
            if to_write == 0 {
                return;
            }
            if let Ok(mut chunk) = state.producer.write_chunk_uninit(to_write) {
                let (first, second) = chunk.as_mut_slices();
                let mut byte_idx = 0usize;
                for slot in first.iter_mut() {
                    let s = f32::from_le_bytes([
                        bytes[byte_idx],
                        bytes[byte_idx + 1],
                        bytes[byte_idx + 2],
                        bytes[byte_idx + 3],
                    ]);
                    slot.write(s);
                    byte_idx += 4;
                }
                for slot in second.iter_mut() {
                    let s = f32::from_le_bytes([
                        bytes[byte_idx],
                        bytes[byte_idx + 1],
                        bytes[byte_idx + 2],
                        bytes[byte_idx + 3],
                    ]);
                    slot.write(s);
                    byte_idx += 4;
                }
                // SAFETY: Every slot in `first` and `second` (`to_write` total) was initialized.
                unsafe { chunk.commit_all() };
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!(
                "PipeWire capture listener register failed: {e}"
            )));
            return;
        }
    };

    let pod_bytes = match build_f32_format_pod(u32::from(cfg.channels)) {
        Ok(b) => b,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        let _ = ready_tx.send(Err("failed to parse serialized SPA audio format pod".into()));
        return;
    };
    let mut params = [pod];

    if let Err(e) = stream.connect(
        Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("PipeWire capture stream connect failed: {e}")));
        return;
    }

    if ready_tx.send(Ok(cmd_tx)).is_err() {
        warn!("PipeWire capture caller dropped before stream start");
        return;
    }

    mainloop.run();
    drop(listener);
    drop(stream);
}

fn run_playback_loop(
    cfg: StreamConfig,
    consumer: rtrb::Consumer<f32>,
    telemetry: Arc<StreamTelemetry>,
    ready_tx: mpsc::SyncSender<Result<pw::channel::Sender<PwCommand>, String>>,
) {
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoop init failed: {e}")));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire Context init failed: {e}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire daemon connect failed: {e}")));
            return;
        }
    };

    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCommand>();
    let quit_loop = mainloop.clone();
    let _cmd_attach = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCommand::Quit => quit_loop.quit(),
    });
    let _core_listener = quit_on_core_error(&core, &mainloop, &cfg.stream_name);

    let mut props = properties! {
        *pw::keys::APP_NAME => "Entmoot",
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_LATENCY => "480/48000",
        *pw::keys::AUDIO_CHANNELS => cfg.channels.to_string(),
    };
    if let Some(target) = &cfg.device_id {
        props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
    }

    let stream = match pw::stream::StreamBox::new(&core, &cfg.stream_name, props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire playback Stream::new failed: {e}")));
            return;
        }
    };

    struct PlaybackState {
        consumer: rtrb::Consumer<f32>,
        channels: usize,
        telemetry: Arc<StreamTelemetry>,
    }

    let listener = match stream
        .add_local_listener_with_user_data(PlaybackState {
            consumer,
            channels: usize::from(cfg.channels),
            telemetry,
        })
        .state_changed(quit_on_stream_failure(&mainloop, &cfg.stream_name))
        .process(|stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let stride = size_of::<f32>() * state.channels;
            let req_frames = buffer.requested() as usize;
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let written_frames = if let Some(slice) = data.data() {
                let max_frames = slice.len() / stride;
                let n_frames = if req_frames > 0 {
                    req_frames.min(max_frames)
                } else {
                    max_frames.min(480)
                };
                let needed_samples = n_frames * state.channels;
                let available = state.consumer.slots();
                let to_read = needed_samples.min(available) / state.channels * state.channels;
                if to_read < needed_samples {
                    state.telemetry.record_xrun();
                }

                let mut byte_idx = 0usize;
                if to_read > 0
                    && let Ok(chunk) = state.consumer.read_chunk(to_read)
                {
                    let (first, second) = chunk.as_slices();
                    for &s in first.iter().chain(second.iter()) {
                        slice[byte_idx..byte_idx + 4].copy_from_slice(&s.to_le_bytes());
                        byte_idx += 4;
                    }
                    chunk.commit_all();
                }

                // Pad any remaining bytes with silence on underrun.
                let total_bytes = n_frames * stride;
                if byte_idx < total_bytes {
                    slice[byte_idx..total_bytes].fill(0);
                }
                n_frames
            } else {
                0
            };

            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (written_frames * stride) as u32;
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!(
                "PipeWire playback listener register failed: {e}"
            )));
            return;
        }
    };

    let pod_bytes = match build_f32_format_pod(u32::from(cfg.channels)) {
        Ok(b) => b,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        let _ = ready_tx.send(Err("failed to parse serialized SPA audio format pod".into()));
        return;
    };
    let mut params = [pod];

    if let Err(e) = stream.connect(
        Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("PipeWire playback stream connect failed: {e}")));
        return;
    }

    if ready_tx.send(Ok(cmd_tx)).is_err() {
        warn!("PipeWire playback caller dropped before stream start");
        return;
    }

    mainloop.run();
    drop(listener);
    drop(stream);
}

fn build_f32_format_pod(channels: u32) -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(SAMPLE_RATE);
    audio_info.set_channels(channels);

    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|e| {
            error!(error = ?e, "failed to serialize PipeWire SPA format pod");
            format!("SPA format pod serialization failed: {e:?}")
        })
}
