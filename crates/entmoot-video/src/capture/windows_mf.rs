//! Windows webcam capture via Media Foundation (`MFEnumDeviceSources` + `IMFSourceReader`).
//!
//! Enables `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` so Media Foundation automatically decodes
//! camera MJPEG / YUY2 streams into tightly packed [`PixelFormat::Nv12`] frames (falling back to
//! `I420`, `YUY2`, or `RGB32`/BGRA when needed).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMF2DBuffer2, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaSource,
    IMFMediaType, IMFSample, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_VERSION, MF2DBuffer_LockFlags_Read, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
    MFSTARTUP_LITE, MFShutdown, MFStartup, MFVideoFormat_I420, MFVideoFormat_MJPG,
    MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoFormat_YUY2,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{AgileReference, GUID, Interface, PWSTR};

use super::{
    CaptureError, CaptureSessionInfo, CaptureStopHandle, LatestCaptureSlot, VideoCaptureStream,
    WebcamConfig, WebcamDeviceInfo, normalize_even_dimensions,
};
use crate::{PixelFormat, VideoFrame};

const FIRST_VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// Output pixel format negotiated with `IMFSourceReader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MfOutputFormat {
    Nv12,
    I420,
    Yuy2,
    Rgb32,
}

impl MfOutputFormat {
    fn from_guid(guid: GUID) -> Option<Self> {
        if guid == MFVideoFormat_NV12 {
            Some(Self::Nv12)
        } else if guid == MFVideoFormat_I420 {
            Some(Self::I420)
        } else if guid == MFVideoFormat_YUY2 {
            Some(Self::Yuy2)
        } else if guid == MFVideoFormat_RGB32 {
            Some(Self::Rgb32)
        } else {
            None
        }
    }

    fn default_stride(self, width: u32) -> i32 {
        match self {
            Self::Nv12 | Self::I420 => width as i32,
            Self::Yuy2 => (width * 2) as i32,
            Self::Rgb32 => (width * 4) as i32,
        }
    }
}

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Result<Self, CaptureError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM in another apartment; valid to use without uninit.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(CaptureError::Backend(format!(
                "CoInitializeEx failed: {}",
                windows::core::Error::from(hr)
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn startup() -> Result<Self, CaptureError> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .map_err(|e| CaptureError::Backend(format!("MFStartup failed: {e}")))?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

/// Owned list of `IMFActivate` handles allocated by `MFEnumDeviceSources`.
struct MfDeviceList {
    ptr: *mut Option<IMFActivate>,
    count: u32,
}

impl MfDeviceList {
    fn enumerate_cameras() -> Result<Self, CaptureError> {
        let mut attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs, 1) }
            .map_err(|e| CaptureError::Backend(format!("MFCreateAttributes failed: {e}")))?;
        let attrs = attrs.ok_or_else(|| {
            CaptureError::Backend("MFCreateAttributes returned null attributes".into())
        })?;
        unsafe {
            attrs.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
        }
        .map_err(|e| CaptureError::Backend(format!("SetGUID(VIDCAP) failed: {e}")))?;

        let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe { MFEnumDeviceSources(&attrs, &mut ptr, &mut count) }
            .map_err(|e| CaptureError::Backend(format!("MFEnumDeviceSources failed: {e}")))?;
        Ok(Self { ptr, count })
    }

    fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.ptr.is_null() || self.count == 0 {
            &[]
        } else {
            // SAFETY: `MFEnumDeviceSources` initialized `count` contiguous `IMFActivate*` slots.
            unsafe { std::slice::from_raw_parts(self.ptr, self.count as usize) }
        }
    }
}

impl Drop for MfDeviceList {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Drops each COM interface pointer once and frees the CoTaskMem array.
            unsafe {
                let slice = std::slice::from_raw_parts_mut(self.ptr, self.count as usize);
                for item in slice {
                    let _ = item.take();
                }
                CoTaskMemFree(Some(self.ptr.cast()));
            }
        }
    }
}

/// Longest wait for the capture thread to end when stopping. It normally ends within a frame.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

struct MfWebcamStopHandle {
    stop_flag: Arc<AtomicBool>,
    slot: LatestCaptureSlot,
    /// The camera, which stopping shuts down: the capture thread may be blocked in `ReadSample`,
    /// waiting for a frame that a camera that stopped delivering never sends. `None` if it
    /// couldn't be shared with this thread.
    camera: Option<AgileReference<IMFMediaSource>>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureStopHandle for MfWebcamStopHandle {}

impl Drop for MfWebcamStopHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.slot.close();
        if let Some(camera) = self.camera.take() {
            shut_down_camera(camera);
        }
        if let Some(handle) = self.thread.take() {
            join_within_stop_timeout(handle);
        }
        info!("stopped Windows Media Foundation webcam capture");
    }
}

/// Shuts `camera` down from the calling thread, which makes a pending `ReadSample` return.
fn shut_down_camera(camera: AgileReference<IMFMediaSource>) {
    let Ok(_com) = ComGuard::init() else {
        return;
    };
    match camera.resolve() {
        Ok(source) => {
            // SAFETY: `source` was resolved for this thread's apartment. The capture thread's
            // own `Shutdown` afterwards fails harmlessly.
            let _ = unsafe { source.Shutdown() };
        }
        Err(e) => debug!(error = %e, "can't reach the webcam to shut it down"),
    }
    // Released while COM is still initialized on this thread.
    drop(camera);
}

/// Joins `handle` if its thread ends within [`STOP_TIMEOUT`]; otherwise leaves the thread to
/// end on its own, so that stopping never hangs.
fn join_within_stop_timeout(handle: JoinHandle<()>) {
    let deadline = Instant::now() + STOP_TIMEOUT;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            warn!("webcam capture thread didn't stop in time; leaving it to end on its own");
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
}

/// What the capture thread reports once the camera is set up.
struct MfReady {
    width: u32,
    height: u32,
    label: String,
    camera: Option<AgileReference<IMFMediaSource>>,
}

/// Enumerates video capture (webcam) devices registered with Windows Media Foundation.
pub fn list_webcam_devices() -> Result<Vec<WebcamDeviceInfo>, CaptureError> {
    let _com = ComGuard::init()?;
    let _mf = MfGuard::startup()?;
    let list = MfDeviceList::enumerate_cameras()?;

    let mut devices = Vec::with_capacity(list.count as usize);
    for (idx, activate) in list.as_slice().iter().enumerate() {
        let Some(activate) = activate.as_ref() else {
            continue;
        };
        let attrs: IMFAttributes = match activate.cast() {
            Ok(a) => a,
            Err(_) => continue,
        };
        let Some(id) = read_attr_string(
            &attrs,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        ) else {
            continue;
        };
        let name = read_attr_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Camera {}", idx + 1));
        devices.push(WebcamDeviceInfo { id, name });
    }
    Ok(devices)
}

/// Starts a Windows Media Foundation webcam capture session.
pub fn start_webcam_capture(cfg: WebcamConfig) -> Result<VideoCaptureStream, CaptureError> {
    let slot = LatestCaptureSlot::new();
    let thread_slot = slot.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<MfReady, CaptureError>>(1);

    let thread = thread::Builder::new()
        .name("entmoot-mf-webcam".to_string())
        .spawn(move || {
            run_mf_webcam_loop(cfg, thread_slot, thread_stop, ready_tx);
        })
        .map_err(|e| {
            CaptureError::Backend(format!("failed to spawn Media Foundation thread: {e}"))
        })?;

    let MfReady {
        width,
        height,
        label,
        camera,
    } = match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(ready)) => ready,
        Ok(Err(e)) => {
            stop_flag.store(true, Ordering::Relaxed);
            slot.close();
            let _ = thread.join();
            return Err(e);
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Relaxed);
            slot.close();
            return Err(CaptureError::Backend(
                "timed out starting Windows Media Foundation webcam capture".into(),
            ));
        }
    };

    let (norm_w, norm_h) = normalize_even_dimensions(width, height).unwrap_or((1280, 720));
    let info = CaptureSessionInfo {
        width: norm_w,
        height: norm_h,
        source_label: label,
        process_id: None,
        restore_token: None,
    };

    info!(
        width = norm_w,
        height = norm_h,
        camera = %info.source_label,
        "started Windows Media Foundation webcam capture"
    );

    Ok(VideoCaptureStream::from_slot(
        info,
        slot.clone(),
        Box::new(MfWebcamStopHandle {
            stop_flag,
            slot,
            camera,
            thread: Some(thread),
        }),
    ))
}

#[derive(Debug, Clone, Copy)]
struct ActiveMediaFormat {
    raw_width: u32,
    raw_height: u32,
    format: MfOutputFormat,
    default_stride: i32,
}

fn run_mf_webcam_loop(
    cfg: WebcamConfig,
    slot: LatestCaptureSlot,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<MfReady, CaptureError>>,
) {
    let setup = (|| -> Result<_, CaptureError> {
        let com = ComGuard::init()?;
        let mf = MfGuard::startup()?;
        let list = MfDeviceList::enumerate_cameras()?;

        let mut chosen: Option<(&IMFActivate, String)> = None;
        for (idx, activate) in list.as_slice().iter().enumerate() {
            let Some(activate) = activate.as_ref() else {
                continue;
            };
            let Ok(attrs) = activate.cast::<IMFAttributes>() else {
                continue;
            };
            let id = read_attr_string(
                &attrs,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            )
            .unwrap_or_default();
            let name = read_attr_string(&attrs, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Camera {}", idx + 1));

            match cfg.device_id.as_deref() {
                Some(wanted) if id == wanted => {
                    chosen = Some((activate, name));
                    break;
                }
                None => {
                    chosen = Some((activate, name));
                    break;
                }
                _ => {}
            }
        }

        let (activate, friendly_name) = match chosen {
            Some(c) => c,
            None => {
                return Err(match cfg.device_id.as_deref() {
                    Some(id) => CaptureError::Backend(format!("webcam device '{id}' not found")),
                    None => CaptureError::NoCameraFound,
                });
            }
        };

        let source: IMFMediaSource = unsafe { activate.ActivateObject() }.map_err(|e| {
            CaptureError::Backend(format!("failed to activate camera '{friendly_name}': {e}"))
        })?;

        let mut reader_attrs: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut reader_attrs, 1) }
            .map_err(|e| CaptureError::Backend(format!("MFCreateAttributes failed: {e}")))?;
        let reader_attrs = reader_attrs
            .ok_or_else(|| CaptureError::Backend("source reader attributes missing".into()))?;
        let _ = unsafe { reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) };

        let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source, &reader_attrs) }
            .map_err(|e| {
                let _ = unsafe { source.Shutdown() };
                CaptureError::Backend(format!("MFCreateSourceReaderFromMediaSource failed: {e}"))
            })?;

        let _ = unsafe { reader.SetStreamSelection(FIRST_VIDEO_STREAM, true) };

        let target_w = cfg.target_width.clamp(160, 3840);
        let target_h = cfg.target_height.clamp(120, 2160);
        let target_fps = cfg.target_fps.clamp(1, 120);

        let active_fmt = configure_reader_media_type(&reader, target_w, target_h, target_fps)?;

        Ok((com, mf, source, reader, active_fmt, friendly_name))
    })();

    let (_com, _mf, source, reader, active_fmt, friendly_name) = match setup {
        Ok(v) => {
            let camera = AgileReference::new(&v.2)
                .inspect_err(|e| debug!(error = %e, "can't share the webcam for stopping it"))
                .ok();
            let _ = ready_tx.send(Ok(MfReady {
                width: v.4.raw_width,
                height: v.4.raw_height,
                label: v.5.clone(),
                camera,
            }));
            v
        }
        Err(e) => {
            warn!(error = %e, "Windows Media Foundation webcam init failed");
            let _ = ready_tx.send(Err(e));
            slot.close();
            return;
        }
    };

    debug!(
        camera = %friendly_name,
        width = active_fmt.raw_width,
        height = active_fmt.raw_height,
        format = ?active_fmt.format,
        stride = active_fmt.default_stride,
        "negotiated Media Foundation webcam format"
    );

    // `None` while the camera's current format is unknown: its frames are then dropped, since
    // reading them with a stale size or layout would misplace every row.
    let mut active_fmt = Some(active_fmt);
    let started_at = Instant::now();
    while !stop_flag.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut sample: Option<IMFSample> = None;
        let hr = unsafe {
            reader.ReadSample(
                FIRST_VIDEO_STREAM,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample),
            )
        };
        if let Err(e) = hr {
            // Stopping shuts the camera down, which fails a pending `ReadSample`.
            if !stop_flag.load(Ordering::Relaxed) {
                warn!(camera = %friendly_name, error = %e, "Media Foundation ReadSample failed");
            }
            break;
        }
        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            active_fmt = match read_current_media_format(&reader) {
                Ok(updated) => {
                    debug!(
                        camera = %friendly_name,
                        width = updated.raw_width,
                        height = updated.raw_height,
                        format = ?updated.format,
                        "Media Foundation webcam format changed"
                    );
                    Some(updated)
                }
                Err(e) => {
                    warn!(
                        camera = %friendly_name,
                        error = %e,
                        "can't read the webcam's new format; dropping its frames until it can"
                    );
                    None
                }
            };
        } else if active_fmt.is_none() {
            active_fmt = read_current_media_format(&reader).ok();
        }
        if (flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32))
            != 0
        {
            info!(camera = %friendly_name, flags, "Media Foundation webcam stream ended");
            break;
        }
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if let (Some(sample), Some(format)) = (sample, active_fmt) {
            let pts_us = started_at.elapsed().as_micros() as u64;
            if let Some(frame) = extract_sample_frame(&sample, format, pts_us) {
                slot.push(frame);
            }
        }
    }

    drop(reader);
    let _ = unsafe { source.Shutdown() };
    slot.close();
}

/// Selects the closest native camera mode to `(target_w, target_h, target_fps)` and then asks
/// Media Foundation's video processor to deliver NV12 (falling back to I420, YUY2, or RGB32).
fn configure_reader_media_type(
    reader: &IMFSourceReader,
    target_w: u32,
    target_h: u32,
    target_fps: u32,
) -> Result<ActiveMediaFormat, CaptureError> {
    let mut best_native: Option<(u64, IMFMediaType)> = None;
    let mut idx = 0u32;
    loop {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(FIRST_VIDEO_STREAM, idx) }) else {
            break;
        };
        idx += 1;

        let Ok(size_packed) = (unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }) else {
            continue;
        };
        let (w, h) = unpack_u64(size_packed);
        if w < 16 || h < 16 {
            continue;
        }
        let (fps_num, fps_den) = unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE) }
            .map(unpack_u64)
            .unwrap_or((30, 1));
        let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
        let rank = subtype_preference_rank(subtype);
        let score = score_native_mode(
            (w, h),
            (fps_num, fps_den),
            rank,
            (target_w, target_h, target_fps),
        );
        if best_native.as_ref().is_none_or(|(best, _)| score < *best) {
            best_native = Some((score, mt));
        }
    }

    let chosen_native = best_native.map(|(_, mt)| mt);
    let chosen_size = chosen_native
        .as_ref()
        .and_then(|mt| unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.ok());
    let chosen_fps = chosen_native
        .as_ref()
        .and_then(|mt| unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE) }.ok());

    if let Some(ref native_mt) = chosen_native {
        let _ = unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, native_mt) };
    }

    // Request an output pixel format our encoder / scaler handles directly; MF video processing
    // decodes MJPEG and converts YUY2/RGB24 into NV12 automatically when available.
    for subtype in [
        MFVideoFormat_NV12,
        MFVideoFormat_I420,
        MFVideoFormat_YUY2,
        MFVideoFormat_RGB32,
    ] {
        let Ok(out_mt) = (unsafe { MFCreateMediaType() }) else {
            continue;
        };
        if unsafe { out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }.is_err()
            || unsafe { out_mt.SetGUID(&MF_MT_SUBTYPE, &subtype) }.is_err()
        {
            continue;
        }
        if let Some(size) = chosen_size {
            let _ = unsafe { out_mt.SetUINT64(&MF_MT_FRAME_SIZE, size) };
        }
        if let Some(fps) = chosen_fps {
            let _ = unsafe { out_mt.SetUINT64(&MF_MT_FRAME_RATE, fps) };
        }
        if unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &out_mt) }.is_ok() {
            return read_current_media_format(reader);
        }
    }

    // Retry without forcing resolution/fps on the partial type in case the camera only exposes
    // a fixed output media type.
    for subtype in [
        MFVideoFormat_NV12,
        MFVideoFormat_I420,
        MFVideoFormat_YUY2,
        MFVideoFormat_RGB32,
    ] {
        let Ok(out_mt) = (unsafe { MFCreateMediaType() }) else {
            continue;
        };
        if unsafe { out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) }.is_err()
            || unsafe { out_mt.SetGUID(&MF_MT_SUBTYPE, &subtype) }.is_err()
        {
            continue;
        }
        if unsafe { reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &out_mt) }.is_ok() {
            return read_current_media_format(reader);
        }
    }

    read_current_media_format(reader)
}

fn read_current_media_format(reader: &IMFSourceReader) -> Result<ActiveMediaFormat, CaptureError> {
    let mt = unsafe { reader.GetCurrentMediaType(FIRST_VIDEO_STREAM) }
        .map_err(|e| CaptureError::Backend(format!("GetCurrentMediaType failed: {e}")))?;
    let size_packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| CaptureError::Backend(format!("MF_MT_FRAME_SIZE missing: {e}")))?;
    let (raw_width, raw_height) = unpack_u64(size_packed);
    let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }
        .map_err(|e| CaptureError::Backend(format!("MF_MT_SUBTYPE missing: {e}")))?;
    let format = MfOutputFormat::from_guid(subtype).ok_or_else(|| {
        CaptureError::Backend(format!("unsupported webcam pixel subtype: {subtype:?}"))
    })?;
    let default_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|v| v as i32)
        .unwrap_or_else(|_| format.default_stride(raw_width));

    Ok(ActiveMediaFormat {
        raw_width,
        raw_height,
        format,
        default_stride,
    })
}

fn subtype_preference_rank(subtype: GUID) -> u64 {
    if subtype == MFVideoFormat_NV12 {
        0
    } else if subtype == MFVideoFormat_I420 {
        1
    } else if subtype == MFVideoFormat_YUY2 {
        2
    } else if subtype == MFVideoFormat_MJPG {
        3
    } else if subtype == MFVideoFormat_RGB32 {
        4
    } else {
        8
    }
}

/// Scores a native camera mode (lower is better), balancing resolution closeness, framerate, and
/// native format efficiency.
fn score_native_mode(
    size: (u32, u32),
    fps: (u32, u32),
    format_rank: u64,
    target: (u32, u32, u32),
) -> u64 {
    let (width, height) = size;
    let (fps_num, fps_den) = fps;
    let (target_w, target_h, target_fps) = target;
    let fps = if fps_den > 0 {
        f64::from(fps_num) / f64::from(fps_den)
    } else {
        0.0
    };
    let dw = u64::from(width.abs_diff(target_w));
    let dh = u64::from(height.abs_diff(target_h));
    // Heavily penalize modes slower than 15 fps so high-res still-photo modes (e.g. 5 fps YUY2)
    // lose to 30 fps MJPEG/NV12 modes at the same resolution.
    let low_fps_penalty = if fps < 15.0 { 10_000_000 } else { 0 };
    let fps_diff = ((fps - f64::from(target_fps)).abs() * 100.0) as u64;
    let res_penalty = (dw + dh) * 1_000;
    low_fps_penalty + res_penalty + fps_diff * 50 + format_rank * 10
}

fn unpack_u64(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

fn read_attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut pwstr = PWSTR::null();
    let mut len = 0u32;
    unsafe { attrs.GetAllocatedString(key, &mut pwstr, &mut len) }.ok()?;
    if pwstr.is_null() {
        return None;
    }
    // SAFETY: `GetAllocatedString` returned a null-terminated UTF-16 buffer of length `len`.
    let out = unsafe {
        let slice = std::slice::from_raw_parts(pwstr.0, len as usize);
        let text = String::from_utf16_lossy(slice);
        CoTaskMemFree(Some(pwstr.0.cast()));
        text
    };
    Some(out)
}

struct Lock2dGuard<'a> {
    buf: &'a IMF2DBuffer,
}

impl Drop for Lock2dGuard<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.buf.Unlock2D() };
    }
}

struct Lock1dGuard<'a> {
    buf: &'a IMFMediaBuffer,
}

impl Drop for Lock1dGuard<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.buf.Unlock() };
    }
}

fn extract_sample_frame(
    sample: &IMFSample,
    active: ActiveMediaFormat,
    pts_us: u64,
) -> Option<VideoFrame> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
    let (w, h) = normalize_even_dimensions(active.raw_width, active.raw_height)?;

    // A 2-D buffer reports its own row pitch, which can differ from the media type's, and how
    // long it is, so that every read can be checked against it.
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer2>() {
        let mut scanline0: *mut u8 = std::ptr::null_mut();
        let mut pitch: i32 = 0;
        let mut start: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: All four are valid out-pointers. The buffer stays locked until `_guard` drops.
        let locked = unsafe {
            buf2d.Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scanline0,
                &mut pitch,
                &mut start,
                &mut len,
            )
        };
        if locked.is_ok() {
            let _guard = Lock2dGuard { buf: &buf2d };
            if start.is_null() || len == 0 || pitch == 0 {
                return None;
            }
            // Only RGB images are stored bottom-up.
            if pitch < 0 && active.format != MfOutputFormat::Rgb32 {
                return None;
            }
            // SAFETY: `Lock2DSize` made `len` bytes from `start` readable until `Unlock2D`.
            let locked = unsafe { std::slice::from_raw_parts(start, len as usize) };
            let bytes = from_first_row(locked, scanline0, pitch, active.raw_height)?;
            return extract_contiguous_bytes(
                bytes,
                pitch,
                w,
                h,
                active.raw_height,
                active.format,
                pts_us,
            );
        }
    }

    let mut data_ptr: *mut u8 = std::ptr::null_mut();
    let mut current_len = 0u32;
    unsafe { buffer.Lock(&mut data_ptr, None, Some(&mut current_len)) }.ok()?;
    let _guard = Lock1dGuard { buf: &buffer };
    if data_ptr.is_null() || current_len == 0 {
        return None;
    }
    // SAFETY: `buffer.Lock` guarantees `data_ptr` is readable for `current_len` bytes until unlock.
    let bytes = unsafe { std::slice::from_raw_parts(data_ptr, current_len as usize) };
    extract_contiguous_bytes(
        bytes,
        active.default_stride,
        w,
        h,
        active.raw_height,
        active.format,
        pts_us,
    )
}

/// The part of a locked 2-D buffer from the image's first row in memory on: the top row
/// (`scanline0`) for a positive `pitch`, the bottom one of `rows` for a negative one. `None` if
/// that row isn't inside `locked`.
fn from_first_row(locked: &[u8], scanline0: *const u8, pitch: i32, rows: u32) -> Option<&[u8]> {
    let rows_above = if pitch < 0 { rows.checked_sub(1)? } else { 0 };
    let back = (rows_above as usize).checked_mul(pitch.unsigned_abs() as usize)?;
    let first_row = scanline0.addr().checked_sub(back)?;
    locked.get(first_row.checked_sub(locked.as_ptr().addr())?..)
}

/// Copies a frame out of `bytes`, which start at the image's first row in memory: a 1-D
/// `IMFMediaBuffer::Lock`, or a 2-D lock cut by [`from_first_row`].
///
/// For negative `stride` (bottom-up RGB32), row 0 in the output corresponds to the last row in
/// `bytes`.
fn extract_contiguous_bytes(
    bytes: &[u8],
    stride: i32,
    width: u32,
    height: u32,
    raw_height: u32,
    format: MfOutputFormat,
    pts_us: u64,
) -> Option<VideoFrame> {
    let w = width as usize;
    let h = height as usize;
    let raw_h = raw_height as usize;
    let abs_stride = stride.unsigned_abs() as usize;

    match format {
        MfOutputFormat::Nv12 => {
            if abs_stride < w {
                return None;
            }
            let y_total = abs_stride.checked_mul(raw_h)?;
            let uv_h = h / 2;
            let needed = y_total.checked_add(abs_stride.checked_mul(uv_h)?)?;
            if bytes.len() < needed {
                return None;
            }
            let mut y_plane = vec![0u8; w * h];
            for y in 0..h {
                y_plane[y * w..(y + 1) * w]
                    .copy_from_slice(&bytes[y * abs_stride..y * abs_stride + w]);
            }
            let mut uv_plane = vec![0u8; w * uv_h];
            for y in 0..uv_h {
                let off = y_total + y * abs_stride;
                uv_plane[y * w..(y + 1) * w].copy_from_slice(&bytes[off..off + w]);
            }
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Nv12,
                pts_us,
                planes: vec![y_plane, uv_plane],
                strides: vec![w, w],
            })
        }
        MfOutputFormat::I420 => {
            if abs_stride < w {
                return None;
            }
            let uv_stride = abs_stride / 2;
            let uv_w = w / 2;
            let uv_h = h / 2;
            let y_total = abs_stride.checked_mul(raw_h)?;
            let u_total = uv_stride.checked_mul(raw_h / 2)?;
            let needed = y_total
                .checked_add(u_total)?
                .checked_add(uv_stride.checked_mul(uv_h)?)?;
            if bytes.len() < needed {
                return None;
            }
            let mut y_plane = vec![0u8; w * h];
            for y in 0..h {
                y_plane[y * w..(y + 1) * w]
                    .copy_from_slice(&bytes[y * abs_stride..y * abs_stride + w]);
            }
            let mut u_plane = vec![0u8; uv_w * uv_h];
            let mut v_plane = vec![0u8; uv_w * uv_h];
            let v_base = y_total + u_total;
            for y in 0..uv_h {
                let u_off = y_total + y * uv_stride;
                let v_off = v_base + y * uv_stride;
                u_plane[y * uv_w..(y + 1) * uv_w].copy_from_slice(&bytes[u_off..u_off + uv_w]);
                v_plane[y * uv_w..(y + 1) * uv_w].copy_from_slice(&bytes[v_off..v_off + uv_w]);
            }
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Yuv420p,
                pts_us,
                planes: vec![y_plane, u_plane, v_plane],
                strides: vec![w, uv_w, uv_w],
            })
        }
        MfOutputFormat::Yuy2 => {
            let row_bytes = w * 2;
            if abs_stride < row_bytes || bytes.len() < abs_stride.checked_mul(h)? {
                return None;
            }
            let mut dst = vec![0u8; row_bytes * h];
            for y in 0..h {
                let off = y * abs_stride;
                dst[y * row_bytes..(y + 1) * row_bytes]
                    .copy_from_slice(&bytes[off..off + row_bytes]);
            }
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Yuyv,
                pts_us,
                planes: vec![dst],
                strides: vec![row_bytes],
            })
        }
        MfOutputFormat::Rgb32 => {
            let row_bytes = w * 4;
            if abs_stride < row_bytes || bytes.len() < abs_stride.checked_mul(raw_h)? {
                return None;
            }
            let mut dst = vec![0u8; row_bytes * h];
            for y in 0..h {
                let src_row = if stride < 0 { raw_h - 1 - y } else { y };
                let off = src_row * abs_stride;
                dst[y * row_bytes..(y + 1) * row_bytes]
                    .copy_from_slice(&bytes[off..off + row_bytes]);
            }
            Some(VideoFrame {
                width,
                height,
                format: PixelFormat::Bgra,
                pts_us,
                planes: vec![dst],
                strides: vec![row_bytes],
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_webcam_devices_succeeds_cleanly() {
        // Succeeds even on headless Windows machines with zero attached webcams.
        let devices = list_webcam_devices().expect("Media Foundation camera enumeration");
        for dev in devices {
            assert!(!dev.id.is_empty());
            assert!(!dev.name.is_empty());
        }
    }

    #[test]
    fn mode_scoring_prefers_720p30_mjpg_over_high_res_5fps() {
        let mjpg_720p30 = score_native_mode((1280, 720), (30, 1), 3, (1280, 720, 30));
        let yuy2_720p5 = score_native_mode((1280, 720), (5, 1), 2, (1280, 720, 30));
        let nv12_720p30 = score_native_mode((1280, 720), (30, 1), 0, (1280, 720, 30));
        let nv12_480p30 = score_native_mode((640, 480), (30, 1), 0, (1280, 720, 30));

        assert!(nv12_720p30 < mjpg_720p30);
        assert!(mjpg_720p30 < nv12_480p30);
        assert!(mjpg_720p30 < yuy2_720p5);
    }

    #[test]
    fn contiguous_nv12_and_bottom_up_rgb32_extraction() {
        // NV12 with padded stride (width=4, stride=8, height=4).
        let mut nv12 = vec![0u8; 8 * 6];
        for y in 0..4 {
            nv12[y * 8..y * 8 + 4].fill(20 + y as u8);
        }
        for y in 0..2 {
            nv12[(4 + y) * 8..(4 + y) * 8 + 4].fill(128 + y as u8);
        }
        let frame = extract_contiguous_bytes(&nv12, 8, 4, 4, 4, MfOutputFormat::Nv12, 123).unwrap();
        frame.validate().unwrap();
        assert_eq!(frame.format, PixelFormat::Nv12);
        assert_eq!(frame.planes[0][0..4], [20, 20, 20, 20]);
        assert_eq!(frame.planes[0][12..16], [23, 23, 23, 23]);
        assert_eq!(frame.planes[1][4..8], [129, 129, 129, 129]);

        // Bottom-up RGB32 (negative stride): last source row becomes top output row.
        let mut rgb = vec![0u8; 2 * 4 * 2];
        rgb[0..8].fill(10); // bottom row in memory
        rgb[8..16].fill(200); // top row in memory
        let bgra = extract_contiguous_bytes(&rgb, -8, 2, 2, 2, MfOutputFormat::Rgb32, 456).unwrap();
        bgra.validate().unwrap();
        assert_eq!(bgra.format, PixelFormat::Bgra);
        assert_eq!(&bgra.planes[0][0..8], &[200; 8]);
        assert_eq!(&bgra.planes[0][8..16], &[10; 8]);
    }

    #[test]
    fn locked_2d_buffers_are_read_from_their_first_row_in_memory_and_never_past_it() {
        // Three rows of 8 bytes after 4 bytes the lock doesn't start the image at.
        let locked = [0u8; 4 + 3 * 8];
        let top_down = locked[4..].as_ptr();
        let first = |scanline0: *const u8, pitch| {
            from_first_row(&locked, scanline0, pitch, 3).map(|rest| rest.len())
        };
        assert_eq!(first(top_down, 8), Some(24));
        // Bottom-up: `scanline0` is the top row, the last of the three in memory.
        assert_eq!(first(top_down.wrapping_add(16), -8), Some(24));
        // A pitch or row count that puts the first row before the buffer.
        assert_eq!(first(top_down.wrapping_add(16), -16), None);
        assert_eq!(first(locked.as_ptr().wrapping_sub(1), 8), None);
        // Past the end: an empty slice, which every format then refuses.
        assert_eq!(first(top_down.wrapping_add(24), 8), Some(0));
        assert_eq!(first(top_down.wrapping_add(25), 8), None);
    }
}
