//! Linux Wayland & X11 screen capture via XDG Desktop Portal (`ashpd`) + PipeWire video stream.

use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::sync::{Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use futures_util::StreamExt;
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::buffer::DataType;
use spa::param::ParamType;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::format_utils::parse_format;
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, Property, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use super::{
    CaptureConfig, CaptureError, CaptureSessionInfo, CaptureStopHandle, LatestCaptureSlot,
    ScreenCaptureStream, normalize_even_dimensions,
};
use crate::{PixelFormat, VideoFrame};

static PW_VIDEO_INIT: Once = Once::new();

pub(super) fn ensure_pw_init() {
    PW_VIDEO_INIT.call_once(|| {
        pw::init();
    });
}

enum PwVideoCommand {
    Quit,
}

/// The negotiated size, or why the stream didn't start.
type PwReadyResult = Result<(u32, u32), String>;

struct LinuxPortalStopHandle {
    cmd_tx: pw::channel::Sender<PwVideoCommand>,
    slot: LatestCaptureSlot,
    thread: Option<JoinHandle<()>>,
    /// Dropped last, which makes [`hold_portal_session`] close the portal session.
    _session_holder: oneshot::Sender<()>,
}

impl CaptureStopHandle for LinuxPortalStopHandle {}

impl Drop for LinuxPortalStopHandle {
    fn drop(&mut self) {
        self.slot.close();
        let _ = self.cmd_tx.send(PwVideoCommand::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("stopped Linux XDG Portal / PipeWire screen capture");
    }
}

/// Keeps the portal session open until the sender of `released` is dropped, then closes it, which
/// clears the compositor's share badge.
///
/// Closes `slot` if the compositor ends the session first: the shared window was closed, or the
/// user stopped sharing from the desktop's own indicator. PipeWire then just sends no more frames.
async fn hold_portal_session(
    session: Session<Screencast>,
    slot: LatestCaptureSlot,
    mut released: oneshot::Receiver<()>,
) {
    match session.receive_closed().await {
        Ok(closed) => {
            let mut closed = std::pin::pin!(closed);
            tokio::select! {
                _ = &mut released => {}
                Some(_) = closed.next() => {
                    info!("compositor ended the screen share; closing its capture");
                    slot.close();
                    return;
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "can't watch the ScreenCast session for being closed");
            let _ = released.await;
        }
    }
    let _ = session.close().await;
}

/// Opens an XDG Desktop Portal ScreenCast dialog and starts a PipeWire video capture thread.
pub async fn start_screen_capture(cfg: CaptureConfig) -> Result<ScreenCaptureStream, CaptureError> {
    let proxy = Screencast::new().await.map_err(|e| {
        CaptureError::Portal(format!("failed to connect to ScreenCast portal: {e}"))
    })?;

    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|e| CaptureError::Portal(format!("CreateSession failed: {e}")))?;

    let cursor_mode = if cfg.include_cursor {
        CursorMode::Embedded
    } else {
        CursorMode::Hidden
    };

    let mut select_opts = SelectSourcesOptions::default()
        .set_sources(SourceType::Monitor | SourceType::Window)
        .set_cursor_mode(cursor_mode)
        .set_multiple(false)
        .set_persist_mode(PersistMode::ExplicitlyRevoked);
    if let Some(token) = cfg.restore_token.as_deref() {
        select_opts = select_opts.set_restore_token(token);
    }

    proxy
        .select_sources(&session, select_opts)
        .await
        .map_err(map_portal_error)?
        .response()
        .map_err(map_portal_error)?;

    let streams = proxy
        .start(&session, None, StartCastOptions::default())
        .await
        .map_err(map_portal_error)?
        .response()
        .map_err(map_portal_error)?;

    let restore_token = streams.restore_token().map(ToOwned::to_owned);
    let stream_meta = streams
        .streams()
        .first()
        .ok_or_else(|| CaptureError::Portal("ScreenCast portal returned no streams".into()))?;
    let node_id = stream_meta.pipe_wire_node_id();
    let portal_size = stream_meta.size();

    let pw_fd = proxy
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .map_err(|e| CaptureError::Portal(format!("OpenPipeWireRemote failed: {e}")))?;

    ensure_pw_init();

    let slot = LatestCaptureSlot::new();
    let thread_slot = slot.clone();
    let target_fps = cfg.target_fps.clamp(1, 240);

    let (ready_tx, ready_rx) = mpsc::sync_channel::<PwReadyResult>(1);
    // Made here rather than on the capture thread so a startup that times out can still stop it.
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwVideoCommand>();

    let thread = thread::Builder::new()
        .name("entmoot-pw-video-cap".to_string())
        .spawn(move || {
            run_pipewire_video_loop(
                pw_fd,
                node_id,
                target_fps,
                portal_size,
                thread_slot,
                ready_tx,
                cmd_rx,
            );
        })
        .map_err(|e| {
            CaptureError::Backend(format!(
                "failed to spawn PipeWire video capture thread: {e}"
            ))
        })?;

    // Wait for PipeWire format negotiation (up to 5 s) without blocking the Tokio worker thread.
    let ready = tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .map_err(|_| CaptureError::Backend("PipeWire video startup join failed".into()))?;

    let (width, height) = match ready {
        Ok(Ok(v)) => v,
        Ok(Err(msg)) => {
            let _ = session.close().await;
            let _ = thread.join();
            return Err(CaptureError::Backend(msg));
        }
        Err(_) => {
            slot.close();
            // The thread may still be running its main loop: stop it rather than leak it, along
            // with its PipeWire connection. It exits on its own; joining here could block.
            let _ = cmd_tx.send(PwVideoCommand::Quit);
            let _ = session.close().await;
            return Err(CaptureError::Backend(
                "timed out waiting for PipeWire screencast format negotiation".into(),
            ));
        }
    };

    let (norm_w, norm_h) = normalize_even_dimensions(width, height).unwrap_or((1920, 1080));
    let info = CaptureSessionInfo {
        width: norm_w,
        height: norm_h,
        source_label: format!("PipeWire ScreenCast ({norm_w}x{norm_h})"),
        process_id: None,
        restore_token,
    };

    info!(
        node_id,
        width = norm_w,
        height = norm_h,
        target_fps,
        "started Linux XDG Portal / PipeWire screen capture"
    );

    let (session_holder, released) = oneshot::channel();
    tokio::spawn(hold_portal_session(session, slot.clone(), released));

    Ok(ScreenCaptureStream::from_slot(
        info,
        slot.clone(),
        Box::new(LinuxPortalStopHandle {
            cmd_tx,
            slot,
            thread: Some(thread),
            _session_holder: session_holder,
        }),
    ))
}

pub(super) fn map_portal_error(err: ashpd::Error) -> CaptureError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => CaptureError::Cancelled,
        other => CaptureError::Portal(other.to_string()),
    }
}

struct PwVideoState {
    slot: LatestCaptureSlot,
    format: VideoFormat,
    width: u32,
    height: u32,
    started_at: Instant,
    ready_tx: Option<mpsc::SyncSender<PwReadyResult>>,
    unsupported_warned: bool,
}

fn run_pipewire_video_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    target_fps: u32,
    portal_size: Option<(i32, i32)>,
    slot: LatestCaptureSlot,
    ready_tx: mpsc::SyncSender<PwReadyResult>,
    cmd_rx: pw::channel::Receiver<PwVideoCommand>,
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
    let core = match context.connect_fd_rc(pw_fd, None) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire portal fd connect failed: {e}")));
            return;
        }
    };

    let quit_loop = mainloop.clone();
    let _cmd_attach = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwVideoCommand::Quit => quit_loop.quit(),
    });

    let props = properties! {
        *pw::keys::APP_NAME => "Entmoot",
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };

    let stream = match pw::stream::StreamBox::new(&core, "Entmoot Screen Capture", props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire video Stream::new failed: {e}")));
            return;
        }
    };

    let (init_w, init_h) = portal_size
        .and_then(|(w, h)| {
            if w > 0 && h > 0 {
                Some((w as u32, h as u32))
            } else {
                None
            }
        })
        .unwrap_or((1920, 1080));

    let state = PwVideoState {
        slot: slot.clone(),
        format: VideoFormat::Unknown,
        width: init_w,
        height: init_h,
        started_at: Instant::now(),
        ready_tx: Some(ready_tx),
        unsupported_warned: false,
    };

    let quit_on_err = mainloop.clone();
    let listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_stream, state, _old, new| {
            debug!(?new, "PipeWire video capture stream state changed");
            if let pw::stream::StreamState::Error(err) = new {
                warn!(error = %err, "PipeWire video capture stream entered error state");
                if let Some(tx) = state.ready_tx.take() {
                    let _ = tx.send(Err(format!("PipeWire video stream error: {err}")));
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
                "negotiated PipeWire screencast format"
            );

            // Request CPU-readable buffer memory (MemPtr / MemFd) so Stage-1 encoding works
            // reliably across Wayland compositors without tiling/modifier detiling.
            if let Ok(buf_pod_bytes) = build_cpu_buffer_params_pod()
                && let Some(buf_pod) = Pod::from_bytes(&buf_pod_bytes)
            {
                let mut params = [buf_pod];
                if let Err(e) = stream.update_params(&mut params) {
                    warn!(error = %e, "failed to advertise PipeWire video buffer params");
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
                VideoFormat::NV12 => extract_nv12_planes(datas, width, height, pts_us),
                other => {
                    if !state.unsupported_warned {
                        state.unsupported_warned = true;
                        warn!(format = ?other, "unsupported PipeWire video pixel format");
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
            warn!(error = %e, "PipeWire video listener registration failed");
            return;
        }
    };

    let format_pod_bytes = match build_video_format_pod(target_fps) {
        Ok(b) => b,
        Err(e) => {
            warn!(error = %e, "failed to serialize PipeWire video format pod");
            return;
        }
    };
    let Some(format_pod) = Pod::from_bytes(&format_pod_bytes) else {
        warn!("failed to parse serialized PipeWire video format pod");
        return;
    };
    let mut params = [format_pod];

    if let Err(e) = stream.connect(
        Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        warn!(error = %e, node_id, "PipeWire video stream connect failed");
        slot.close();
        return;
    }

    mainloop.run();
    slot.close();
    drop(listener);
    drop(stream);
}

fn build_video_format_pod(target_fps: u32) -> Result<Vec<u8>, String> {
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
                        default: Id(VideoFormat::BGRx.as_raw()),
                        alternatives: vec![
                            Id(VideoFormat::BGRx.as_raw()),
                            Id(VideoFormat::BGRA.as_raw()),
                            Id(VideoFormat::RGBx.as_raw()),
                            Id(VideoFormat::RGBA.as_raw()),
                            Id(VideoFormat::NV12.as_raw()),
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
                            width: 1920,
                            height: 1080,
                        },
                        min: Rectangle {
                            width: 16,
                            height: 16,
                        },
                        max: Rectangle {
                            width: 7680,
                            height: 4320,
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
                        min: Fraction { num: 0, denom: 1 },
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
        .map_err(|e| format!("SPA video format pod serialize error: {e:?}"))?;
    Ok(bytes)
}

pub(super) fn build_cpu_buffer_params_pod() -> Result<Vec<u8>, String> {
    let data_types =
        ((1u32 << DataType::MemPtr.as_raw()) | (1u32 << DataType::MemFd.as_raw())) as i32;
    let obj = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property::new(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: data_types,
                    flags: vec![data_types],
                },
            ))),
        )],
    };

    let mut bytes = Vec::new();
    PodSerializer::serialize(Cursor::new(&mut bytes), &Value::Object(obj))
        .map_err(|e| format!("SPA buffer params pod serialize error: {e:?}"))?;
    Ok(bytes)
}

pub(super) fn extract_packed_rgba_plane(
    data: &mut spa::buffer::Data,
    pixel_format: PixelFormat,
    width: u32,
    height: u32,
    pts_us: u64,
) -> Option<VideoFrame> {
    let offset = data.chunk().offset() as usize;
    let size = data.chunk().size() as usize;
    let chunk_stride = data.chunk().stride();
    let row_bytes = width as usize * 4;
    let src_stride = if chunk_stride > 0 {
        chunk_stride as usize
    } else {
        row_bytes
    };
    if size == 0 || src_stride < row_bytes {
        return None;
    }

    with_readable_data_bytes(data, offset, size, |src| {
        let h = height as usize;
        let needed = (h - 1).saturating_mul(src_stride).saturating_add(row_bytes);
        if src.len() < needed {
            return None;
        }
        let mut dst = vec![0u8; row_bytes * h];
        for y in 0..h {
            let s_off = y * src_stride;
            let d_off = y * row_bytes;
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
        Some(VideoFrame {
            width,
            height,
            format: pixel_format,
            pts_us,
            planes: vec![dst],
            strides: vec![row_bytes],
        })
    })
}

pub(super) fn extract_nv12_planes(
    datas: &mut [spa::buffer::Data],
    width: u32,
    height: u32,
    pts_us: u64,
) -> Option<VideoFrame> {
    let w = width as usize;
    let h = height as usize;
    let uv_h = h / 2;

    if datas.len() >= 2 {
        let y_off = datas[0].chunk().offset() as usize;
        let y_size = datas[0].chunk().size() as usize;
        let y_stride = (datas[0].chunk().stride().max(0) as usize).max(w);

        let uv_off = datas[1].chunk().offset() as usize;
        let uv_size = datas[1].chunk().size() as usize;
        let uv_stride = (datas[1].chunk().stride().max(0) as usize).max(w);

        let (first, rest) = datas.split_at_mut(1);
        let y_plane = with_readable_data_bytes(&mut first[0], y_off, y_size, |src| {
            copy_2d_plane(src, y_stride, w, h)
        })?;
        let uv_plane = with_readable_data_bytes(&mut rest[0], uv_off, uv_size, |src| {
            copy_2d_plane(src, uv_stride, w, uv_h)
        })?;
        return Some(VideoFrame {
            width,
            height,
            format: PixelFormat::Nv12,
            pts_us,
            planes: vec![y_plane, uv_plane],
            strides: vec![w, w],
        });
    }

    // Single contiguous NV12 buffer (Y plane immediately followed by UV plane).
    let off = datas[0].chunk().offset() as usize;
    let size = datas[0].chunk().size() as usize;
    let stride = (datas[0].chunk().stride().max(0) as usize).max(w);
    with_readable_data_bytes(&mut datas[0], off, size, |src| {
        let y_bytes = stride.saturating_mul(h);
        if src.len() < y_bytes {
            return None;
        }
        let y_plane = copy_2d_plane(&src[..y_bytes], stride, w, h)?;
        let uv_plane = copy_2d_plane(&src[y_bytes..], stride, w, uv_h)?;
        Some(VideoFrame {
            width,
            height,
            format: PixelFormat::Nv12,
            pts_us,
            planes: vec![y_plane, uv_plane],
            strides: vec![w, w],
        })
    })
}

pub(super) fn copy_2d_plane(
    src: &[u8],
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
) -> Option<Vec<u8>> {
    if rows == 0 || src_stride < row_bytes {
        return None;
    }
    let needed = (rows - 1)
        .saturating_mul(src_stride)
        .saturating_add(row_bytes);
    if src.len() < needed {
        return None;
    }
    let mut dst = vec![0u8; row_bytes * rows];
    for y in 0..rows {
        let s = y * src_stride;
        let d = y * row_bytes;
        dst[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
    }
    Some(dst)
}

/// Reads bytes from a PipeWire `spa::buffer::Data`, using `MAP_BUFFERS` when mapped or falling
/// back to a read-only `mmap` for unmapped `MemFd` buffers.
pub(super) fn with_readable_data_bytes<T>(
    data: &mut spa::buffer::Data,
    offset: usize,
    size: usize,
    f: impl FnOnce(&[u8]) -> Option<T>,
) -> Option<T> {
    if let Some(mapped) = data.data() {
        let end = offset.checked_add(size)?;
        return if end <= mapped.len() {
            f(&mapped[offset..end])
        } else {
            None
        };
    }

    if data.type_() == DataType::MemFd {
        let fd = data.fd();
        let map_offset = data.as_raw().mapoffset as usize;
        let max_size = data.as_raw().maxsize as usize;
        let map_len = map_offset.checked_add(max_size)?;
        let start = map_offset.checked_add(offset)?;
        let end = start.checked_add(size)?;
        if fd < 0 || map_len == 0 || end > map_len {
            return None;
        }

        // SAFETY: Valid PipeWire MemFd mapped read-only for the duration of `f`, then unmapped.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        // SAFETY: `ptr` is a valid read-only mapping of length `map_len`, and `end <= map_len`.
        let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>().add(start), size) };
        let res = f(slice);
        // SAFETY: `ptr` and `map_len` match the `mmap` call above.
        unsafe {
            libc::munmap(ptr, map_len);
        }
        return res;
    }

    None
}
