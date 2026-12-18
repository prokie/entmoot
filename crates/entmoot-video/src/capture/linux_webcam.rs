//! Linux webcam capture via XDG Desktop Portal `Camera` + PipeWire, with direct PipeWire and
//! V4L2 (`/dev/video*`) fallbacks.
//!
//! - Uses `ashpd::desktop::camera::Camera` first so sandboxed/Wayland sessions prompt cleanly
//!   for camera permission and stream over the portal-provided PipeWire file descriptor.
//! - If the user explicitly denies/cancels the portal prompt, returns [`CaptureError::Cancelled`]
//!   immediately without bypassing the portal.
//! - If no Camera portal is available on the desktop, falls back to direct PipeWire
//!   (`Video/Source`) and then V4L2 memory-mapped capture (`NV12`, `YUYV`, or `YUV420P`).

use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::fs;
use std::io::Cursor;
use std::mem::{size_of, zeroed};
use std::os::fd::OwnedFd;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ashpd::desktop::camera::Camera;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils::parse_format;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};
use tracing::{debug, info, warn};

use super::linux_portal::{
    build_cpu_buffer_params_pod, copy_2d_plane, ensure_pw_init, extract_nv12_planes,
    extract_packed_rgba_plane, map_portal_error, with_readable_data_bytes,
};
use super::{
    CaptureError, CaptureSessionInfo, CaptureStopHandle, LatestCaptureSlot, VideoCaptureStream,
    WebcamConfig, WebcamDeviceInfo, normalize_even_dimensions,
};
use crate::{PixelFormat, VideoFrame};

const PW_DEVICE_PREFIX: &str = "pw:";
const V4L2_DEVICE_PREFIX: &str = "v4l2:";

/// How long [`enumerate_pipewire_cameras`] waits for the PipeWire daemon to list its nodes.
const ENUMERATION_TIMEOUT: Duration = Duration::from_secs(3);

/// Enumerates webcam devices via PipeWire (`Video/Source`), falling back to V4L2 `/dev/video*`.
pub fn list_webcam_devices() -> Result<Vec<WebcamDeviceInfo>, CaptureError> {
    if let Ok(pw_cams) = list_pipewire_cameras()
        && !pw_cams.is_empty()
    {
        return Ok(pw_cams);
    }
    Ok(list_v4l2_cameras())
}

/// Starts a Linux webcam capture session via XDG Camera portal + PipeWire, with direct PipeWire
/// and V4L2 fallbacks.
pub async fn start_webcam_capture(cfg: WebcamConfig) -> Result<VideoCaptureStream, CaptureError> {
    if let Some(dev_path) = cfg
        .device_id
        .as_deref()
        .and_then(|id| id.strip_prefix(V4L2_DEVICE_PREFIX))
    {
        let dev_path = dev_path.to_string();
        let cfg_clone = cfg.clone();
        return tokio::task::spawn_blocking(move || start_v4l2_capture(&dev_path, cfg_clone))
            .await
            .map_err(|_| CaptureError::Backend("V4L2 webcam startup task panicked".into()))?;
    }

    let pw_target = cfg
        .device_id
        .as_deref()
        .and_then(|id| id.strip_prefix(PW_DEVICE_PREFIX))
        .map(ToOwned::to_owned);

    // 1. Try XDG Desktop Portal Camera -> PipeWire remote fd.
    match open_camera_portal_fd().await {
        Ok(pw_fd) => {
            return start_pipewire_camera(Some(pw_fd), pw_target, cfg).await;
        }
        Err(CaptureError::Cancelled) => return Err(CaptureError::Cancelled),
        Err(CaptureError::NoCameraFound) => return Err(CaptureError::NoCameraFound),
        Err(portal_err) => {
            debug!(
                error = %portal_err,
                "XDG Camera portal unavailable; trying direct PipeWire / V4L2 fallback"
            );
        }
    }

    // 2. Try direct PipeWire daemon connection (`Video/Source`).
    match start_pipewire_camera(None, pw_target, cfg.clone()).await {
        Ok(stream) => return Ok(stream),
        Err(pw_err) => {
            debug!(
                error = %pw_err,
                "direct PipeWire camera capture unavailable; trying V4L2 fallback"
            );
        }
    }

    // 3. Fall back to the first V4L2 capture node under `/dev/video*`.
    tokio::task::spawn_blocking(move || {
        let cams = list_v4l2_cameras();
        let first = cams.first().ok_or(CaptureError::NoCameraFound)?;
        let path = first
            .id
            .strip_prefix(V4L2_DEVICE_PREFIX)
            .unwrap_or(&first.id);
        start_v4l2_capture(path, cfg)
    })
    .await
    .map_err(|_| CaptureError::Backend("V4L2 webcam fallback task panicked".into()))?
}

async fn open_camera_portal_fd() -> Result<OwnedFd, CaptureError> {
    let proxy = Camera::new()
        .await
        .map_err(|e| CaptureError::Portal(format!("failed to connect to Camera portal: {e}")))?;
    let present = proxy
        .is_present()
        .await
        .map_err(|e| CaptureError::Portal(format!("Camera.IsCameraPresent failed: {e}")))?;
    if !present {
        return Err(CaptureError::NoCameraFound);
    }
    proxy
        .request_access(Default::default())
        .await
        .map_err(map_portal_error)?
        .response()
        .map_err(map_portal_error)?;
    proxy
        .open_pipe_wire_remote(Default::default())
        .await
        .map_err(|e| CaptureError::Portal(format!("Camera.OpenPipeWireRemote failed: {e}")))
}

fn list_pipewire_cameras() -> Result<Vec<WebcamDeviceInfo>, CaptureError> {
    ensure_pw_init();
    let handle = thread::Builder::new()
        .name("entmoot-pw-enum-cams".to_string())
        .spawn(enumerate_pipewire_cameras)
        .map_err(|e| {
            CaptureError::Backend(format!("failed to spawn PipeWire camera enum thread: {e}"))
        })?;
    handle
        .join()
        .map_err(|_| CaptureError::Backend("PipeWire camera enumeration thread panicked".into()))?
}

fn enumerate_pipewire_cameras() -> Result<Vec<WebcamDeviceInfo>, CaptureError> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| CaptureError::Backend(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| CaptureError::Backend(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| CaptureError::Backend(format!("PipeWire daemon connect failed: {e}")))?;
    let registry = core
        .get_registry()
        .map_err(|e| CaptureError::Backend(format!("PipeWire get_registry failed: {e}")))?;

    let progress = Rc::new(Cell::new(Enumeration::Running));
    let devices: Rc<RefCell<Vec<WebcamDeviceInfo>>> = Rc::new(RefCell::new(Vec::new()));

    let pending = core
        .sync(0)
        .map_err(|e| CaptureError::Backend(format!("PipeWire core.sync failed: {e}")))?;

    let on_done = Rc::clone(&progress);
    let quit_on_done = mainloop.clone();
    let on_error = Rc::clone(&progress);
    let quit_on_error = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                on_done.set(Enumeration::Done);
                quit_on_done.quit();
            }
        })
        .error(move |id, _seq, res, message| {
            // An error on the core itself means the connection is gone, and `done` never comes.
            if id == pw::core::PW_ID_CORE {
                warn!(
                    code = res,
                    error = message,
                    "PipeWire daemon failed while listing cameras"
                );
                on_error.set(Enumeration::Failed);
                quit_on_error.quit();
            }
        })
        .register();

    // Without this, a daemon that never answers would hang every caller listing devices.
    let on_timeout = Rc::clone(&progress);
    let quit_on_timeout = mainloop.clone();
    let timeout = mainloop.loop_().add_timer(move |_expirations| {
        if on_timeout.get() == Enumeration::Running {
            on_timeout.set(Enumeration::TimedOut);
        }
        quit_on_timeout.quit();
    });
    timeout
        .update_timer(Some(ENUMERATION_TIMEOUT), None)
        .into_result()
        .map_err(|e| CaptureError::Backend(format!("PipeWire timer setup failed: {e}")))?;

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
            if props.get("media.class") != Some("Video/Source") {
                return;
            }
            let Some(node_name) = props.get("node.name") else {
                return;
            };
            let display_name = props
                .get("node.description")
                .or_else(|| props.get("node.nick"))
                .unwrap_or(node_name);
            let id = format!("{PW_DEVICE_PREFIX}{node_name}");
            let mut list = devices_clone.borrow_mut();
            if !list.iter().any(|d| d.id == id) {
                list.push(WebcamDeviceInfo {
                    id,
                    name: display_name.to_string(),
                });
            }
        })
        .register();

    while progress.get() == Enumeration::Running {
        mainloop.run();
    }
    match progress.get() {
        Enumeration::Running | Enumeration::Done => {}
        Enumeration::Failed => {
            return Err(CaptureError::Backend(
                "PipeWire daemon failed while listing cameras".into(),
            ));
        }
        Enumeration::TimedOut => {
            warn!(
                timeout = ?ENUMERATION_TIMEOUT,
                "PipeWire daemon didn't list its cameras in time"
            );
            return Err(CaptureError::Backend(
                "timed out listing PipeWire cameras".into(),
            ));
        }
    }

    let mut result = devices.borrow().clone();
    result.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(result)
}

/// How far [`enumerate_pipewire_cameras`] has got.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Enumeration {
    Running,
    Done,
    Failed,
    TimedOut,
}

enum PwCamCommand {
    Quit,
}

/// The negotiated size, or why the stream didn't start.
type PwCamReady = Result<(u32, u32), String>;

struct PwCameraStopHandle {
    cmd_tx: pw::channel::Sender<PwCamCommand>,
    slot: LatestCaptureSlot,
    thread: Option<JoinHandle<()>>,
}

impl CaptureStopHandle for PwCameraStopHandle {}

impl Drop for PwCameraStopHandle {
    fn drop(&mut self) {
        self.slot.close();
        let _ = self.cmd_tx.send(PwCamCommand::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("stopped Linux PipeWire webcam capture");
    }
}

async fn start_pipewire_camera(
    pw_fd: Option<OwnedFd>,
    target_node: Option<String>,
    cfg: WebcamConfig,
) -> Result<VideoCaptureStream, CaptureError> {
    ensure_pw_init();

    let slot = LatestCaptureSlot::new();
    let thread_slot = slot.clone();
    let target_w = cfg.target_width.clamp(160, 3840);
    let target_h = cfg.target_height.clamp(120, 2160);
    let target_fps = cfg.target_fps.clamp(1, 120);
    let label_hint = target_node
        .clone()
        .unwrap_or_else(|| "PipeWire Camera".to_string());

    let (ready_tx, ready_rx) = mpsc::sync_channel::<PwCamReady>(1);
    // Made here rather than on the capture thread so a startup that times out can still stop it.
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCamCommand>();

    let thread = thread::Builder::new()
        .name("entmoot-pw-webcam".to_string())
        .spawn(move || {
            let request = PwCamRequest {
                node: target_node,
                width: target_w,
                height: target_h,
                fps: target_fps,
            };
            run_pipewire_camera_loop(pw_fd, request, thread_slot, ready_tx, cmd_rx);
        })
        .map_err(|e| {
            CaptureError::Backend(format!("failed to spawn PipeWire webcam thread: {e}"))
        })?;

    let ready = tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .map_err(|_| CaptureError::Backend("PipeWire webcam startup join failed".into()))?;

    let (width, height) = match ready {
        Ok(Ok(v)) => v,
        Ok(Err(msg)) => {
            let _ = thread.join();
            return Err(CaptureError::Backend(msg));
        }
        Err(_) => {
            slot.close();
            // The thread may still be running its main loop: stop it rather than leak it, along
            // with the camera. It exits on its own; joining here could block.
            let _ = cmd_tx.send(PwCamCommand::Quit);
            return Err(CaptureError::Backend(
                "timed out waiting for PipeWire webcam format negotiation".into(),
            ));
        }
    };

    let (norm_w, norm_h) = normalize_even_dimensions(width, height).unwrap_or((1280, 720));
    let info = CaptureSessionInfo {
        width: norm_w,
        height: norm_h,
        source_label: format!("{label_hint} ({norm_w}x{norm_h})"),
        process_id: None,
        restore_token: None,
    };

    info!(
        width = norm_w,
        height = norm_h,
        target_fps,
        "started Linux PipeWire webcam capture"
    );

    Ok(VideoCaptureStream::from_slot(
        info,
        slot.clone(),
        Box::new(PwCameraStopHandle {
            cmd_tx,
            slot,
            thread: Some(thread),
        }),
    ))
}

struct PwCamState {
    slot: LatestCaptureSlot,
    format: VideoFormat,
    width: u32,
    height: u32,
    started_at: Instant,
    ready_tx: Option<mpsc::SyncSender<PwCamReady>>,
    unsupported_warned: bool,
}

/// The camera and format [`run_pipewire_camera_loop`] asks PipeWire for.
struct PwCamRequest {
    /// The node to connect to, or `None` for the default camera.
    node: Option<String>,
    width: u32,
    height: u32,
    fps: u32,
}

fn run_pipewire_camera_loop(
    pw_fd: Option<OwnedFd>,
    request: PwCamRequest,
    slot: LatestCaptureSlot,
    ready_tx: mpsc::SyncSender<PwCamReady>,
    cmd_rx: pw::channel::Receiver<PwCamCommand>,
) {
    let PwCamRequest {
        node: target_node,
        width: target_w,
        height: target_h,
        fps: target_fps,
    } = request;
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
    let core = match pw_fd {
        Some(fd) => context.connect_fd_rc(fd, None),
        None => context.connect_rc(None),
    };
    let core = match core {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire camera connect failed: {e}")));
            return;
        }
    };

    let quit_loop = mainloop.clone();
    let _cmd_attach = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCamCommand::Quit => quit_loop.quit(),
    });

    let mut props = properties! {
        *pw::keys::APP_NAME => "Entmoot",
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Camera",
    };
    if let Some(target) = target_node.as_deref() {
        props.insert(*pw::keys::TARGET_OBJECT, target);
    }

    let stream = match pw::stream::StreamBox::new(&core, "Entmoot Webcam Capture", props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire webcam Stream::new failed: {e}")));
            return;
        }
    };

    let state = PwCamState {
        slot: slot.clone(),
        format: VideoFormat::Unknown,
        width: target_w,
        height: target_h,
        started_at: Instant::now(),
        ready_tx: Some(ready_tx),
        unsupported_warned: false,
    };

    let quit_on_err = mainloop.clone();
    let listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_stream, state, _old, new| {
            debug!(?new, "PipeWire webcam stream state changed");
            if let pw::stream::StreamState::Error(err) = new {
                warn!(error = %err, "PipeWire webcam stream entered error state");
                if let Some(tx) = state.ready_tx.take() {
                    let _ = tx.send(Err(format!("PipeWire webcam stream error: {err}")));
                }
                state.slot.close();
                quit_on_err.quit();
            }
        })
        .param_changed(|stream, state, id, param| {
            let Some(pod) = param else { return };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = parse_format(pod) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            let mut info = VideoInfoRaw::new();
            if info.parse(pod).is_err() {
                return;
            }
            state.format = info.format();
            let rect = info.size();
            if rect.width > 0 && rect.height > 0 {
                state.width = rect.width;
                state.height = rect.height;
            }
            debug!(
                format = ?state.format,
                width = state.width,
                height = state.height,
                "negotiated PipeWire webcam format"
            );

            if let Ok(buf_pod_bytes) = build_cpu_buffer_params_pod()
                && let Some(buf_pod) = Pod::from_bytes(&buf_pod_bytes)
            {
                let mut params = [buf_pod];
                if let Err(e) = stream.update_params(&mut params) {
                    warn!(error = %e, "failed to advertise PipeWire webcam buffer params");
                }
            }

            if let Some(tx) = state.ready_tx.take() {
                let _ = tx.send(Ok((state.width, state.height)));
            }
        })
        .process(|stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some((width, height)) = normalize_even_dimensions(state.width, state.height) else {
                return;
            };
            let pts_us = state.started_at.elapsed().as_micros() as u64;
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }

            let frame = match state.format {
                VideoFormat::NV12 => extract_nv12_planes(datas, width, height, pts_us),
                VideoFormat::YUY2 => extract_yuyv_plane(&mut datas[0], width, height, pts_us),
                VideoFormat::I420 => extract_i420_planes(datas, width, height, pts_us),
                VideoFormat::BGRx | VideoFormat::BGRA => extract_packed_rgba_plane(
                    &mut datas[0],
                    PixelFormat::Bgra,
                    width,
                    height,
                    pts_us,
                ),
                VideoFormat::RGBx | VideoFormat::RGBA => extract_packed_rgba_plane(
                    &mut datas[0],
                    PixelFormat::Rgba,
                    width,
                    height,
                    pts_us,
                ),
                other => {
                    if !state.unsupported_warned {
                        state.unsupported_warned = true;
                        warn!(format = ?other, "unsupported PipeWire webcam pixel format");
                    }
                    None
                }
            };

            if let Some(frame) = frame {
                state.slot.push(frame);
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            warn!(error = %e, "PipeWire webcam listener registration failed");
            return;
        }
    };

    let format_pod_bytes = match build_webcam_format_pod(target_w, target_h, target_fps) {
        Ok(b) => b,
        Err(e) => {
            warn!(error = %e, "failed to serialize PipeWire webcam format pod");
            return;
        }
    };
    let Some(format_pod) = Pod::from_bytes(&format_pod_bytes) else {
        warn!("failed to parse serialized PipeWire webcam format pod");
        return;
    };
    let mut params = [format_pod];

    if let Err(e) = stream.connect(
        Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        warn!(error = %e, "PipeWire webcam stream connect failed");
        slot.close();
        return;
    }

    mainloop.run();
    slot.close();
    drop(listener);
    drop(stream);
}

fn build_webcam_format_pod(
    target_w: u32,
    target_h: u32,
    target_fps: u32,
) -> Result<Vec<u8>, String> {
    let max_fps = target_fps.max(60);
    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                Value::Id(Id(MediaType::Video.as_raw())),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                Value::Id(Id(MediaSubtype::Raw.as_raw())),
            ),
            Property::new(
                FormatProperties::VideoFormat.as_raw(),
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(VideoFormat::NV12.as_raw()),
                        alternatives: vec![
                            Id(VideoFormat::NV12.as_raw()),
                            Id(VideoFormat::YUY2.as_raw()),
                            Id(VideoFormat::I420.as_raw()),
                            Id(VideoFormat::BGRx.as_raw()),
                            Id(VideoFormat::BGRA.as_raw()),
                            Id(VideoFormat::RGBx.as_raw()),
                            Id(VideoFormat::RGBA.as_raw()),
                        ],
                    },
                ))),
            ),
            Property::new(
                FormatProperties::VideoSize.as_raw(),
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle {
                            width: target_w,
                            height: target_h,
                        },
                        min: Rectangle {
                            width: 160,
                            height: 120,
                        },
                        max: Rectangle {
                            width: 3840,
                            height: 2160,
                        },
                    },
                ))),
            ),
            Property::new(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction {
                            num: target_fps,
                            denom: 1,
                        },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction {
                            num: max_fps,
                            denom: 1,
                        },
                    },
                ))),
            ),
        ],
    };

    let mut bytes = Vec::new();
    PodSerializer::serialize(Cursor::new(&mut bytes), &Value::Object(obj))
        .map_err(|e| format!("SPA webcam format pod serialize error: {e:?}"))?;
    Ok(bytes)
}

fn extract_yuyv_plane(
    data: &mut spa::buffer::Data,
    width: u32,
    height: u32,
    pts_us: u64,
) -> Option<VideoFrame> {
    let offset = data.chunk().offset() as usize;
    let size = data.chunk().size() as usize;
    let chunk_stride = data.chunk().stride();
    let row_bytes = width as usize * 2;
    let src_stride = if chunk_stride > 0 {
        chunk_stride as usize
    } else {
        row_bytes
    };
    if size == 0 || src_stride < row_bytes {
        return None;
    }
    with_readable_data_bytes(data, offset, size, |src| {
        let dst = copy_2d_plane(src, src_stride, row_bytes, height as usize)?;
        Some(VideoFrame {
            width,
            height,
            format: PixelFormat::Yuyv,
            pts_us,
            planes: vec![dst],
            strides: vec![row_bytes],
        })
    })
}

fn extract_i420_planes(
    datas: &mut [spa::buffer::Data],
    width: u32,
    height: u32,
    pts_us: u64,
) -> Option<VideoFrame> {
    let w = width as usize;
    let h = height as usize;
    let uv_w = w / 2;
    let uv_h = h / 2;

    if datas.len() >= 3 {
        let y_off = datas[0].chunk().offset() as usize;
        let y_size = datas[0].chunk().size() as usize;
        let y_stride = (datas[0].chunk().stride().max(0) as usize).max(w);

        let u_off = datas[1].chunk().offset() as usize;
        let u_size = datas[1].chunk().size() as usize;
        let u_stride = (datas[1].chunk().stride().max(0) as usize).max(uv_w);

        let v_off = datas[2].chunk().offset() as usize;
        let v_size = datas[2].chunk().size() as usize;
        let v_stride = (datas[2].chunk().stride().max(0) as usize).max(uv_w);

        let (d0, rest) = datas.split_at_mut(1);
        let (d1, d2) = rest.split_at_mut(1);
        let y_plane = with_readable_data_bytes(&mut d0[0], y_off, y_size, |src| {
            copy_2d_plane(src, y_stride, w, h)
        })?;
        let u_plane = with_readable_data_bytes(&mut d1[0], u_off, u_size, |src| {
            copy_2d_plane(src, u_stride, uv_w, uv_h)
        })?;
        let v_plane = with_readable_data_bytes(&mut d2[0], v_off, v_size, |src| {
            copy_2d_plane(src, v_stride, uv_w, uv_h)
        })?;
        return Some(VideoFrame {
            width,
            height,
            format: PixelFormat::Yuv420p,
            pts_us,
            planes: vec![y_plane, u_plane, v_plane],
            strides: vec![w, uv_w, uv_w],
        });
    }

    // Single contiguous I420 buffer.
    let off = datas[0].chunk().offset() as usize;
    let size = datas[0].chunk().size() as usize;
    let stride = (datas[0].chunk().stride().max(0) as usize).max(w);
    let uv_stride = stride / 2;
    with_readable_data_bytes(&mut datas[0], off, size, |src| {
        let y_bytes = stride.checked_mul(h)?;
        let u_bytes = uv_stride.checked_mul(uv_h)?;
        if src.len() < y_bytes.checked_add(u_bytes)? {
            return None;
        }
        let y_plane = copy_2d_plane(&src[..y_bytes], stride, w, h)?;
        let u_plane = copy_2d_plane(&src[y_bytes..y_bytes + u_bytes], uv_stride, uv_w, uv_h)?;
        let v_plane = copy_2d_plane(&src[y_bytes + u_bytes..], uv_stride, uv_w, uv_h)?;
        Some(VideoFrame {
            width,
            height,
            format: PixelFormat::Yuv420p,
            pts_us,
            planes: vec![y_plane, u_plane, v_plane],
            strides: vec![w, uv_w, uv_w],
        })
    })
}

// --- Direct V4L2 fallback (`/dev/video*`) ---

const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;
const V4L2_CAP_STREAMING: u32 = 0x0400_0000;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

const V4L2_PIX_FMT_NV12: u32 = u32::from_le_bytes(*b"NV12");
const V4L2_PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");
const V4L2_PIX_FMT_YU12: u32 = u32::from_le_bytes(*b"YU12");

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn v4l2_ioc(dir: u32, nr: u32, size: usize) -> libc::Ioctl {
    ((dir << 30) | ((size as u32) << 16) | ((b'V' as u32) << 8) | nr) as libc::Ioctl
}

const VIDIOC_QUERYCAP: libc::Ioctl = v4l2_ioc(IOC_READ, 0, size_of::<V4l2Capability>());
const VIDIOC_S_FMT: libc::Ioctl = v4l2_ioc(IOC_READ | IOC_WRITE, 5, size_of::<V4l2Format>());
const VIDIOC_REQBUFS: libc::Ioctl =
    v4l2_ioc(IOC_READ | IOC_WRITE, 8, size_of::<V4l2RequestBuffers>());
const VIDIOC_QUERYBUF: libc::Ioctl = v4l2_ioc(IOC_READ | IOC_WRITE, 9, size_of::<V4l2Buffer>());
const VIDIOC_QBUF: libc::Ioctl = v4l2_ioc(IOC_READ | IOC_WRITE, 15, size_of::<V4l2Buffer>());
const VIDIOC_DQBUF: libc::Ioctl = v4l2_ioc(IOC_READ | IOC_WRITE, 17, size_of::<V4l2Buffer>());
const VIDIOC_STREAMON: libc::Ioctl = v4l2_ioc(IOC_WRITE, 18, size_of::<i32>());
const VIDIOC_STREAMOFF: libc::Ioctl = v4l2_ioc(IOC_WRITE, 19, size_of::<i32>());
const VIDIOC_S_PARM: libc::Ioctl = v4l2_ioc(IOC_READ | IOC_WRITE, 22, size_of::<V4l2StreamParm>());

#[repr(C)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
union V4l2FormatFmt {
    pix: V4l2PixFormat,
    _align: *mut libc::c_void,
    raw_data: [u8; 200],
}

#[repr(C)]
struct V4l2Format {
    type_: u32,
    fmt: V4l2FormatFmt,
}

#[repr(C)]
struct V4l2RequestBuffers {
    count: u32,
    type_: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
union V4l2BufferM {
    offset: u32,
    userptr: libc::c_ulong,
    planes: *mut libc::c_void,
    fd: i32,
}

#[repr(C)]
struct V4l2Buffer {
    index: u32,
    type_: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: libc::timeval,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m: V4l2BufferM,
    length: u32,
    reserved2: u32,
    request_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Fract {
    numerator: u32,
    denominator: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2CaptureParm {
    capability: u32,
    capturemode: u32,
    timeperframe: V4l2Fract,
    extendedmode: u32,
    readbuffers: u32,
    reserved: [u32; 4],
}

#[repr(C)]
union V4l2StreamParmU {
    capture: V4l2CaptureParm,
    raw_data: [u8; 200],
}

#[repr(C)]
struct V4l2StreamParm {
    type_: u32,
    parm: V4l2StreamParmU,
}

fn c_str_field(bytes: &[u8]) -> String {
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..len]).trim().to_string()
}

fn list_v4l2_cameras() -> Vec<WebcamDeviceInfo> {
    let mut entries: Vec<(u32, String)> = fs::read_dir("/dev")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let suffix = name.strip_prefix("video")?;
            let index: u32 = suffix.parse().ok()?;
            Some((index, format!("/dev/{name}")))
        })
        .collect();
    entries.sort_by_key(|(idx, _)| *idx);

    let mut out = Vec::new();
    for (_, path) in entries {
        let Ok(c_path) = CString::new(path.as_str()) else {
            continue;
        };
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if fd < 0 {
            continue;
        }
        let mut cap: V4l2Capability = unsafe { zeroed() };
        let rc = unsafe { libc::ioctl(fd, VIDIOC_QUERYCAP, &mut cap) };
        unsafe { libc::close(fd) };
        if rc < 0 {
            continue;
        }
        let effective = if (cap.capabilities & V4L2_CAP_DEVICE_CAPS) != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        if (effective & V4L2_CAP_VIDEO_CAPTURE) == 0 || (effective & V4L2_CAP_STREAMING) == 0 {
            continue;
        }
        let card = c_str_field(&cap.card);
        let name = if card.is_empty() { path.clone() } else { card };
        out.push(WebcamDeviceInfo {
            id: format!("{V4L2_DEVICE_PREFIX}{path}"),
            name,
        });
    }
    out
}

struct V4l2StopHandle {
    stop_flag: Arc<AtomicBool>,
    slot: LatestCaptureSlot,
    thread: Option<JoinHandle<()>>,
}

impl CaptureStopHandle for V4l2StopHandle {}

impl Drop for V4l2StopHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.slot.close();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("stopped Linux V4L2 webcam capture");
    }
}

struct MmapBuffer {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: Each `MmapBuffer` exclusively owns its kernel V4L2 mmap region and is transferred
// once from `start_v4l2_capture` to the dedicated capture thread before streaming reads begin.
unsafe impl Send for MmapBuffer {}

impl Drop for MmapBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                libc::munmap(self.ptr.cast(), self.len);
            }
        }
    }
}

fn start_v4l2_capture(
    dev_path: &str,
    cfg: WebcamConfig,
) -> Result<VideoCaptureStream, CaptureError> {
    let c_path = CString::new(dev_path)
        .map_err(|_| CaptureError::Backend(format!("invalid V4L2 path '{dev_path}'")))?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    if fd < 0 {
        return Err(CaptureError::Backend(format!(
            "failed to open V4L2 device '{dev_path}': {}",
            std::io::Error::last_os_error()
        )));
    }

    let mut cap: V4l2Capability = unsafe { zeroed() };
    if unsafe { libc::ioctl(fd, VIDIOC_QUERYCAP, &mut cap) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(CaptureError::Backend(format!(
            "VIDIOC_QUERYCAP failed on '{dev_path}': {err}"
        )));
    }
    let label = {
        let card = c_str_field(&cap.card);
        if card.is_empty() {
            dev_path.to_string()
        } else {
            card
        }
    };

    let target_w = cfg.target_width.clamp(160, 3840);
    let target_h = cfg.target_height.clamp(120, 2160);
    let target_fps = cfg.target_fps.clamp(1, 120);

    let mut negotiated_pix = None;
    for fourcc in [V4L2_PIX_FMT_NV12, V4L2_PIX_FMT_YUYV, V4L2_PIX_FMT_YU12] {
        let mut fmt: V4l2Format = unsafe { zeroed() };
        fmt.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        fmt.fmt.pix = V4l2PixFormat {
            width: target_w,
            height: target_h,
            pixelformat: fourcc,
            field: 0,
            bytesperline: 0,
            sizeimage: 0,
            colorspace: 0,
            priv_: 0,
            flags: 0,
            enc: 0,
            quantization: 0,
            xfer_func: 0,
        };
        if unsafe { libc::ioctl(fd, VIDIOC_S_FMT, &mut fmt) } == 0 {
            let pix = unsafe { fmt.fmt.pix };
            if matches!(
                pix.pixelformat,
                V4L2_PIX_FMT_NV12 | V4L2_PIX_FMT_YUYV | V4L2_PIX_FMT_YU12
            ) {
                negotiated_pix = Some(pix);
                break;
            }
        }
    }

    let Some(pix) = negotiated_pix else {
        unsafe { libc::close(fd) };
        return Err(CaptureError::Backend(format!(
            "V4L2 device '{dev_path}' does not expose NV12, YUYV, or YUV420P"
        )));
    };

    // Best-effort framerate request.
    let mut parm: V4l2StreamParm = unsafe { zeroed() };
    parm.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    parm.parm.capture.timeperframe = V4l2Fract {
        numerator: 1,
        denominator: target_fps,
    };
    let _ = unsafe { libc::ioctl(fd, VIDIOC_S_PARM, &mut parm) };

    let mut req: V4l2RequestBuffers = unsafe { zeroed() };
    req.count = 4;
    req.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
    req.memory = V4L2_MEMORY_MMAP;
    if unsafe { libc::ioctl(fd, VIDIOC_REQBUFS, &mut req) } < 0 || req.count == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(CaptureError::Backend(format!(
            "VIDIOC_REQBUFS failed on '{dev_path}': {err}"
        )));
    }

    let mut buffers = Vec::with_capacity(req.count as usize);
    for i in 0..req.count {
        let mut buf: V4l2Buffer = unsafe { zeroed() };
        buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        buf.memory = V4L2_MEMORY_MMAP;
        buf.index = i;
        if unsafe { libc::ioctl(fd, VIDIOC_QUERYBUF, &mut buf) } < 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(CaptureError::Backend(format!(
                "VIDIOC_QUERYBUF failed: {err}"
            )));
        }
        let offset = unsafe { buf.m.offset } as libc::off_t;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                buf.length as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                offset,
            )
        };
        if ptr == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(CaptureError::Backend(format!("V4L2 mmap failed: {err}")));
        }
        buffers.push(MmapBuffer {
            ptr: ptr.cast(),
            len: buf.length as usize,
        });
        if unsafe { libc::ioctl(fd, VIDIOC_QBUF, &mut buf) } < 0 {
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(CaptureError::Backend(format!("VIDIOC_QBUF failed: {err}")));
        }
    }

    let mut stream_type = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
    if unsafe { libc::ioctl(fd, VIDIOC_STREAMON, &mut stream_type) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(CaptureError::Backend(format!(
            "VIDIOC_STREAMON failed: {err}"
        )));
    }

    let (norm_w, norm_h) = normalize_even_dimensions(pix.width, pix.height).unwrap_or((640, 480));
    let slot = LatestCaptureSlot::new();
    let thread_slot = slot.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);

    let thread = thread::Builder::new()
        .name("entmoot-v4l2-webcam".to_string())
        .spawn(move || {
            run_v4l2_loop(fd, pix, buffers, thread_slot, thread_stop);
        })
        .map_err(|e| {
            let _ = unsafe { libc::ioctl(fd, VIDIOC_STREAMOFF, &mut stream_type) };
            unsafe { libc::close(fd) };
            CaptureError::Backend(format!("failed to spawn V4L2 capture thread: {e}"))
        })?;

    info!(
        device = %dev_path,
        width = norm_w,
        height = norm_h,
        "started Linux V4L2 webcam capture"
    );

    Ok(VideoCaptureStream::from_slot(
        CaptureSessionInfo {
            width: norm_w,
            height: norm_h,
            source_label: label,
            process_id: None,
            restore_token: None,
        },
        slot.clone(),
        Box::new(V4l2StopHandle {
            stop_flag,
            slot,
            thread: Some(thread),
        }),
    ))
}

fn run_v4l2_loop(
    fd: i32,
    pix: V4l2PixFormat,
    buffers: Vec<MmapBuffer>,
    slot: LatestCaptureSlot,
    stop_flag: Arc<AtomicBool>,
) {
    let started_at = Instant::now();
    let Some((width, height)) = normalize_even_dimensions(pix.width, pix.height) else {
        slot.close();
        unsafe { libc::close(fd) };
        return;
    };

    while !stop_flag.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let poll_rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        if poll_rc == 0 {
            continue;
        }
        if poll_rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!(error = %err, "V4L2 poll failed");
            break;
        }

        let mut buf: V4l2Buffer = unsafe { zeroed() };
        buf.type_ = V4L2_BUF_TYPE_VIDEO_CAPTURE;
        buf.memory = V4L2_MEMORY_MMAP;
        if unsafe { libc::ioctl(fd, VIDIOC_DQBUF, &mut buf) } < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                continue;
            }
            warn!(error = %err, "VIDIOC_DQBUF failed");
            break;
        }

        if let Some(mapped) = buffers.get(buf.index as usize) {
            let used = (buf.bytesused as usize).min(mapped.len);
            // SAFETY: `mapped.ptr` is an active mmap of `mapped.len >= used` bytes.
            let slice = unsafe { std::slice::from_raw_parts(mapped.ptr, used) };
            let pts_us = started_at.elapsed().as_micros() as u64;
            if let Some(frame) = extract_v4l2_frame(slice, pix, width, height, pts_us) {
                slot.push(frame);
            }
        }

        if unsafe { libc::ioctl(fd, VIDIOC_QBUF, &mut buf) } < 0 {
            warn!(error = %std::io::Error::last_os_error(), "VIDIOC_QBUF failed");
            break;
        }
    }

    let mut stream_type = V4L2_BUF_TYPE_VIDEO_CAPTURE as i32;
    let _ = unsafe { libc::ioctl(fd, VIDIOC_STREAMOFF, &mut stream_type) };
    drop(buffers);
    unsafe { libc::close(fd) };
    slot.close();
}

fn extract_v4l2_frame(
    src: &[u8],
    pix: V4l2PixFormat,
    width: u32,
    height: u32,
    pts_us: u64,
) -> Option<VideoFrame> {
    let w = width as usize;
    let h = height as usize;
    let raw_h = pix.height as usize;

    match pix.pixelformat {
        V4L2_PIX_FMT_NV12 => {
            let stride = (pix.bytesperline as usize).max(w);
            let y_bytes = stride.checked_mul(raw_h)?;
            if src.len() < y_bytes {
                return None;
            }
            let y_plane = copy_2d_plane(&src[..y_bytes], stride, w, h)?;
            let uv_plane = copy_2d_plane(&src[y_bytes..], stride, w, h / 2)?;
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Nv12,
                pts_us,
                planes: vec![y_plane, uv_plane],
                strides: vec![w, w],
            })
        }
        V4L2_PIX_FMT_YUYV => {
            let row_bytes = w * 2;
            let stride = (pix.bytesperline as usize).max(row_bytes);
            let dst = copy_2d_plane(src, stride, row_bytes, h)?;
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Yuyv,
                pts_us,
                planes: vec![dst],
                strides: vec![row_bytes],
            })
        }
        V4L2_PIX_FMT_YU12 => {
            let stride = (pix.bytesperline as usize).max(w);
            let uv_stride = stride / 2;
            let uv_w = w / 2;
            let uv_h = h / 2;
            let y_bytes = stride.checked_mul(raw_h)?;
            let u_bytes = uv_stride.checked_mul(raw_h / 2)?;
            if src.len() < y_bytes.checked_add(u_bytes)? {
                return None;
            }
            let y_plane = copy_2d_plane(&src[..y_bytes], stride, w, h)?;
            let u_plane = copy_2d_plane(&src[y_bytes..y_bytes + u_bytes], uv_stride, uv_w, uv_h)?;
            let v_plane = copy_2d_plane(&src[y_bytes + u_bytes..], uv_stride, uv_w, uv_h)?;
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Yuv420p,
                pts_us,
                planes: vec![y_plane, u_plane, v_plane],
                strides: vec![w, uv_w, uv_w],
            })
        }
        _ => None,
    }
}
