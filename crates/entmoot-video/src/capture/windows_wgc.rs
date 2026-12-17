//! Windows screen & window capture via Windows Graphics Capture (WGC). Frames stay in GPU memory
//! (see `d3d11.rs`), so hardware encoders can read them without a trip through the CPU.
//!
//! Note: Windows-only code is not compiled on Linux hosts; changes here should be verified on a
//! Windows toolchain before release.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFOEXW, ReleaseDC, SRCCOPY,
    SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, Ref};

use super::{
    CaptureConfig, CaptureError, CaptureSessionInfo, CaptureSourceKind, CaptureStopHandle,
    CaptureTargetInfo, CaptureThumbnail, LatestCaptureSlot, ScreenCaptureStream,
    fit_thumbnail_size, normalize_even_dimensions,
};
use crate::GpuDevice;
use crate::d3d11::{TexturePool, texture_desc};

struct WgcStopHandle {
    stop_flag: Arc<AtomicBool>,
    slot: LatestCaptureSlot,
    thread: Option<JoinHandle<()>>,
}

impl CaptureStopHandle for WgcStopHandle {}

impl Drop for WgcStopHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.slot.close();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("stopped Windows Graphics Capture session");
    }
}

/// Enumerates active Windows display monitors and visible top-level application windows (with
/// owning process IDs for automatic WASAPI Process Loopback audio pairing).
pub fn list_capture_targets() -> Result<Vec<CaptureTargetInfo>, CaptureError> {
    let mut targets: Vec<CaptureTargetInfo> = Vec::new();

    unsafe extern "system" fn enum_monitor_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<CaptureTargetInfo>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, (&mut info.monitorInfo) as *mut _) }.as_bool() {
            let rc = info.monitorInfo.rcMonitor;
            let width = (rc.right - rc.left).max(0) as u32;
            let height = (rc.bottom - rc.top).max(0) as u32;
            let name_len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let dev_name = String::from_utf16_lossy(&info.szDevice[..name_len]);
            let friendly = if let Some(num) = dev_name.strip_prefix(r"\\.\DISPLAY") {
                format!("Display {num}")
            } else {
                format!(
                    "Display {}",
                    dev_name.strip_prefix(r"\\.\").unwrap_or(&dev_name)
                )
            };
            list.push(CaptureTargetInfo {
                id: format!("monitor:{}", hmon.0 as usize),
                name: format!("{friendly} ({width}×{height})"),
                kind: CaptureSourceKind::Monitor,
                width,
                height,
                process_id: None,
            });
        }
        BOOL(1)
    }

    unsafe extern "system" fn enum_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<CaptureTargetInfo>) };
        if !unsafe { is_shareable_window(hwnd) } {
            return BOOL(1);
        }
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]);
        let mut rc = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rc) }.is_err() {
            return BOOL(1);
        }
        let width = (rc.right - rc.left).max(0) as u32;
        let height = (rc.bottom - rc.top).max(0) as u32;
        if width < 64 || height < 64 {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == std::process::id() {
            return BOOL(1);
        }
        list.push(CaptureTargetInfo {
            id: format!("window:{}", hwnd.0 as usize),
            name: title,
            kind: CaptureSourceKind::Window,
            width,
            height,
            process_id: (pid > 0).then_some(pid),
        });
        BOOL(1)
    }

    let list_ptr = (&mut targets as *mut Vec<CaptureTargetInfo>) as isize;
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_monitor_cb), LPARAM(list_ptr));
        let _ = EnumWindows(Some(enum_window_cb), LPARAM(list_ptr));
    }

    Ok(targets)
}

/// Whether `hwnd` is a window a user would pick to share, by roughly the rules the Alt+Tab
/// switcher uses: visible, not cloaked (suspended UWP apps such as a closed Settings window, or
/// windows on another virtual desktop), not a tool window, and not the desktop itself.
///
/// # Safety
/// `hwnd` must be a window handle from `EnumWindows`.
unsafe fn is_shareable_window(hwnd: HWND) -> bool {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return false;
    }
    let mut cloaked = 0u32;
    let cloaked_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok();
    if cloaked_ok && cloaked != 0 {
        return false;
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
        return false;
    }
    let mut class = [0u16; 32];
    let class_len = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
    // The desktop ("Program Manager"); monitors are offered for that.
    String::from_utf16_lossy(&class[..class_len]) != "Progman"
}

/// Keeps COM's multithreaded apartment alive for the rest of the process.
///
/// Otherwise it ends together with the last thread using it, often the capture thread, and
/// Windows then unloads `GraphicsCapture.dll` while a thread of that library is still finishing
/// the closed session, which crashes the app.
fn keep_com_apartment_alive() {
    static KEPT: Once = Once::new();
    KEPT.call_once(|| {
        // SAFETY: Has no preconditions. The returned cookie is only for undoing the call.
        if let Err(e) = unsafe { CoIncrementMTAUsage() } {
            warn!(error = %e, "failed to keep the COM apartment alive");
        }
    });
}

/// Starts a Windows Graphics Capture (WGC) session for the selected monitor or window target.
pub fn start_screen_capture(cfg: CaptureConfig) -> Result<ScreenCaptureStream, CaptureError> {
    let target = match cfg.source_id.as_deref() {
        Some(id) => list_capture_targets()?
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| CaptureError::Backend(format!("capture target '{id}' not found")))?,
        None => list_capture_targets()?
            .into_iter()
            .find(|t| t.kind == CaptureSourceKind::Monitor)
            .ok_or_else(|| CaptureError::Backend("no Windows display monitors found".into()))?,
    };

    keep_com_apartment_alive();
    let gpu = GpuDevice::create().map_err(|e| CaptureError::Backend(e.to_string()))?;
    let thread_gpu = gpu.clone();
    let slot = LatestCaptureSlot::new();
    let thread_slot = slot.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);
    let target_clone = target.clone();
    let include_cursor = cfg.include_cursor;
    let target_fps = cfg.target_fps.clamp(1, 240);

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, u32), String>>(1);

    let thread = thread::Builder::new()
        .name("entmoot-wgc-cap".to_string())
        .spawn(move || {
            run_wgc_loop(
                target_clone,
                include_cursor,
                target_fps,
                thread_gpu,
                thread_slot,
                thread_stop,
                ready_tx,
            );
        })
        .map_err(|e| CaptureError::Backend(format!("failed to spawn WGC thread: {e}")))?;

    let (width, height) = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| CaptureError::Backend("timed out starting Windows Graphics Capture".into()))?
        .map_err(CaptureError::Backend)?;

    let (norm_w, norm_h) = normalize_even_dimensions(width, height).unwrap_or((1920, 1080));
    let info = CaptureSessionInfo {
        width: norm_w,
        height: norm_h,
        source_label: target.name,
        process_id: target.process_id,
        restore_token: None,
    };

    info!(
        width = norm_w,
        height = norm_h,
        pid = ?info.process_id,
        "started Windows Graphics Capture session"
    );

    Ok(ScreenCaptureStream::from_slot(
        info,
        slot.clone(),
        Box::new(WgcStopHandle {
            stop_flag,
            slot,
            thread: Some(thread),
        }),
    )
    .with_gpu_device(gpu))
}

/// Shortest gap WGC leaves between frames for a `target_fps` share, in 100 ns ticks.
///
/// WGC holds capture to 60 fps unless told otherwise, and only delivers a frame at a display
/// refresh. A limit of exactly one target frame time would wait for the refresh after it (a
/// 120 fps share on a 144 Hz display would get every other refresh, 72 fps), so the limit is half
/// a frame time and the publisher's frame pacer picks frames from what arrives.
fn min_update_interval(target_fps: u32) -> TimeSpan {
    const TICKS_PER_SECOND: i64 = 10_000_000;
    TimeSpan {
        duration: (TICKS_PER_SECOND / (2 * i64::from(target_fps.max(1)))).max(10_000),
    }
}

/// How long a shared window may stay hidden before it counts as closed. Long enough for an app
/// that hides its window for a moment, e.g. a game switching display modes.
const HIDDEN_GRACE: Duration = Duration::from_secs(3);

/// Notices when a shared window is closed.
///
/// Windows Graphics Capture then just stops delivering frames, as it does for a window that
/// doesn't change, and its `Closed` event isn't raised on a thread without a message loop.
struct WindowWatch {
    hwnd: HWND,
    /// When the window was first seen hidden, while it still is.
    hidden_since: Option<Instant>,
}

impl WindowWatch {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            hidden_since: None,
        }
    }

    /// Whether the window has been destroyed, or hidden for [`HIDDEN_GRACE`] (an app that closes
    /// to the tray). Minimized windows, windows on another virtual desktop and windows of an app
    /// that doesn't respond still count as open.
    fn is_closed(&mut self, now: Instant) -> bool {
        // SAFETY: Both calls accept any handle value, also one whose window is gone.
        let (exists, visible) = unsafe {
            (
                IsWindow(Some(self.hwnd)).as_bool(),
                IsWindowVisible(self.hwnd).as_bool(),
            )
        };
        if !exists {
            return true;
        }
        if visible {
            self.hidden_since = None;
            return false;
        }
        let hidden_since = *self.hidden_since.get_or_insert(now);
        now.duration_since(hidden_since) >= HIDDEN_GRACE
    }
}

fn run_wgc_loop(
    target: CaptureTargetInfo,
    include_cursor: bool,
    target_fps: u32,
    gpu: GpuDevice,
    slot: LatestCaptureSlot,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(u32, u32), String>>,
) {
    let init = (|| -> Result<_, String> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let dxgi_device: IDXGIDevice = gpu
            .d3d_device()
            .cast()
            .map_err(|e| format!("IDXGIDevice cast failed: {e}"))?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?;
        let winrt_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| format!("IDirect3DDevice cast failed: {e}"))?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;

        let mut window = None;
        let item: GraphicsCaptureItem = if let Some(raw) = target.id.strip_prefix("monitor:") {
            let ptr_val = raw
                .parse::<usize>()
                .map_err(|_| "invalid monitor target id".to_string())?;
            unsafe { interop.CreateForMonitor(HMONITOR(ptr_val as *mut _)) }
                .map_err(|e| format!("CreateForMonitor failed: {e}"))?
        } else if let Some(raw) = target.id.strip_prefix("window:") {
            let ptr_val = raw
                .parse::<usize>()
                .map_err(|_| "invalid window target id".to_string())?;
            let hwnd = HWND(ptr_val as *mut _);
            window = Some(WindowWatch::new(hwnd));
            unsafe { interop.CreateForWindow(hwnd) }
                .map_err(|e| format!("CreateForWindow failed: {e}"))?
        } else {
            return Err(format!("unknown WGC target id '{}'", target.id));
        };

        let size = item
            .Size()
            .map_err(|e| format!("GraphicsCaptureItem::Size failed: {e}"))?;
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("CreateFreeThreaded failed: {e}"))?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
        let _ = session.SetIsCursorCaptureEnabled(include_cursor);
        let _ = session.SetIsBorderRequired(false);
        // Windows before 11 24H2 (build 26100) has no such setting and stays at its 60 fps.
        if let Err(e) = session.SetMinUpdateInterval(min_update_interval(target_fps)) {
            debug!(target_fps, error = %e, "WGC frame rate limit cannot be raised on this Windows");
        }

        let cb_stop = Arc::clone(&stop_flag);
        let publisher = Mutex::new(FramePublisher {
            textures: TexturePool::new(gpu),
            slot: slot.clone(),
            started_at: Instant::now(),
            copy_failed: false,
        });
        // Size the frame pool's surfaces are (or are about to be) allocated at.
        let pool_size = Mutex::new(size);
        // New target size for the capture thread to reallocate the frame pool at. The callback
        // can't do it: the WinRT device it would need isn't `Send`.
        let pending_resize = Arc::new(Mutex::new(Option::<SizeInt32>::None));
        let cb_pending_resize = Arc::clone(&pending_resize);

        let _token = frame_pool
            .FrameArrived(&TypedEventHandler::new(
                move |pool: Ref<Direct3D11CaptureFramePool>, _| {
                    if cb_stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Ok(pool) = pool.ok() else { return Ok(()) };
                    let Ok(frame) = pool.TryGetNextFrame() else {
                        return Ok(());
                    };
                    let Ok(content) = frame.ContentSize() else {
                        return Ok(());
                    };
                    // A resized target keeps arriving in surfaces of the old size, cropped or
                    // padded, until the pool is reallocated. Meanwhile frames are cropped to
                    // their content.
                    let resized = pool_size.lock().is_ok_and(|mut current| {
                        let changed =
                            current.Width != content.Width || current.Height != content.Height;
                        if changed && content.Width > 0 && content.Height > 0 {
                            *current = content;
                            true
                        } else {
                            false
                        }
                    });
                    if resized && let Ok(mut pending) = cb_pending_resize.lock() {
                        *pending = Some(content);
                    }
                    if let Ok(mut publisher) = publisher.lock() {
                        publisher.publish(&frame, content);
                    }
                    Ok(())
                },
            ))
            .map_err(|e| format!("FrameArrived registration failed: {e}"))?;

        session
            .StartCapture()
            .map_err(|e| format!("StartCapture failed: {e}"))?;
        Ok((
            frame_pool,
            session,
            winrt_device,
            pending_resize,
            window,
            size.Width.max(2) as u32,
            size.Height.max(2) as u32,
        ))
    })();

    let (frame_pool, session, winrt_device, pending_resize, mut window) = match init {
        Ok((pool, session, device, pending, window, width, height)) => {
            let _ = ready_tx.send(Ok((width, height)));
            (pool, session, device, pending, window)
        }
        Err(e) => {
            warn!(error = %e, "Windows Graphics Capture init failed");
            let _ = ready_tx.send(Err(e));
            slot.close();
            return;
        }
    };

    while !stop_flag.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(20));
        if window
            .as_mut()
            .is_some_and(|window| window.is_closed(Instant::now()))
        {
            info!("captured window was closed; ending Windows Graphics Capture session");
            break;
        }
        let resize = pending_resize.lock().ok().and_then(|mut p| p.take());
        if let Some(size) = resize {
            info!(
                width = size.Width,
                height = size.Height,
                "capture target resized; recreating WGC frame pool"
            );
            if let Err(e) = frame_pool.Recreate(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            ) {
                warn!(error = %e, "failed to recreate WGC frame pool after resize");
            }
        }
    }

    let _ = session.Close();
    let _ = frame_pool.Close();
    slot.close();
}

/// Copies captured frames out of the session's surfaces and into the capture slot.
struct FramePublisher {
    textures: TexturePool,
    slot: LatestCaptureSlot,
    started_at: Instant,
    /// Whether a failed copy has been logged; a lost GPU fails every one after it.
    copy_failed: bool,
}

impl FramePublisher {
    /// Publishes `frame` cropped to the target's `content` size (the surface can be larger while
    /// the frame pool catches up with a resize).
    fn publish(&mut self, frame: &Direct3D11CaptureFrame, content: SizeInt32) {
        let Ok(surface) = frame.Surface() else {
            return;
        };
        let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
            return;
        };
        let Ok(texture) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
            return;
        };
        let desc = texture_desc(&texture);
        let Some((width, height)) = normalize_even_dimensions(
            desc.Width.min(content.Width.max(0) as u32),
            desc.Height.min(content.Height.max(0) as u32),
        ) else {
            return;
        };

        let pts_us = self.started_at.elapsed().as_micros() as u64;
        match self.textures.copy_frame(&texture, width, height, pts_us) {
            Ok(Some(frame)) => self.slot.push(frame),
            Ok(None) => self.slot.record_dropped_frame(),
            Err(e) => {
                self.slot.record_dropped_frame();
                if !self.copy_failed {
                    self.copy_failed = true;
                    warn!(error = %e, "failed to copy a captured frame on the GPU");
                }
            }
        }
    }
}

/// `PW_RENDERFULLCONTENT`: asks DWM to compose hardware-accelerated windows (browsers, Electron,
/// DirectComposition) into the target DC.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(0x0000_0002);

struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { ReleaseDC(None, self.0) };
        }
    }
}

struct MemDcGuard(HDC);

impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

struct SelectedBitmapGuard {
    dc: HDC,
    prev: HGDIOBJ,
    bitmap: HBITMAP,
}

impl Drop for SelectedBitmapGuard {
    fn drop(&mut self) {
        if !self.prev.is_invalid() {
            unsafe { SelectObject(self.dc, self.prev) };
        }
        if !self.bitmap.is_invalid() {
            let _ = unsafe { DeleteObject(self.bitmap.into()) };
        }
    }
}

/// Captures small RGBA preview thumbnails for Windows displays (`StretchBlt` from virtual desktop)
/// and visible non-minimized windows (`PrintWindow` + `StretchBlt`) without triggering WGC's
/// capture border.
pub fn capture_target_thumbnails(
    targets: &[CaptureTargetInfo],
    max_width: u32,
    max_height: u32,
) -> HashMap<String, CaptureThumbnail> {
    let mut out = HashMap::new();
    let screen_dc = ScreenDcGuard(unsafe { GetDC(None) });
    if screen_dc.0.is_invalid() {
        return out;
    }

    for target in targets {
        let thumb = match target.kind {
            CaptureSourceKind::Monitor => target
                .id
                .strip_prefix("monitor:")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|raw| {
                    capture_monitor_thumbnail(
                        screen_dc.0,
                        HMONITOR(raw as *mut std::ffi::c_void),
                        max_width,
                        max_height,
                    )
                }),
            CaptureSourceKind::Window => target
                .id
                .strip_prefix("window:")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|raw| {
                    capture_window_thumbnail(
                        screen_dc.0,
                        HWND(raw as *mut std::ffi::c_void),
                        max_width,
                        max_height,
                    )
                }),
        };
        if let Some(thumb) = thumb {
            out.insert(target.id.clone(), thumb);
        }
    }

    out
}

fn capture_monitor_thumbnail(
    screen_dc: HDC,
    hmon: HMONITOR,
    max_width: u32,
    max_height: u32,
) -> Option<CaptureThumbnail> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(hmon, (&mut info.monitorInfo) as *mut _) }.as_bool() {
        return None;
    }
    let rc = info.monitorInfo.rcMonitor;
    let src_w = (rc.right - rc.left).max(0) as u32;
    let src_h = (rc.bottom - rc.top).max(0) as u32;
    let (thumb_w, thumb_h) = fit_thumbnail_size(src_w, src_h, max_width, max_height)?;

    stretch_dc_to_thumbnail(
        screen_dc,
        rc.left,
        rc.top,
        src_w as i32,
        src_h as i32,
        thumb_w,
        thumb_h,
    )
}

fn capture_window_thumbnail(
    screen_dc: HDC,
    hwnd: HWND,
    max_width: u32,
    max_height: u32,
) -> Option<CaptureThumbnail> {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rc) }.ok()?;
    let src_w = (rc.right - rc.left).max(0) as u32;
    let src_h = (rc.bottom - rc.top).max(0) as u32;
    if src_w < 64 || src_h < 64 || src_w > 16_384 || src_h > 16_384 {
        return None;
    }
    let (thumb_w, thumb_h) = fit_thumbnail_size(src_w, src_h, max_width, max_height)?;

    let win_dc = MemDcGuard(unsafe { CreateCompatibleDC(Some(screen_dc)) });
    if win_dc.0.is_invalid() {
        return None;
    }
    let win_bmp = unsafe { CreateCompatibleBitmap(screen_dc, src_w as i32, src_h as i32) };
    if win_bmp.is_invalid() {
        return None;
    }
    let prev = unsafe { SelectObject(win_dc.0, win_bmp.into()) };
    let _win_guard = SelectedBitmapGuard {
        dc: win_dc.0,
        prev,
        bitmap: win_bmp,
    };

    if !unsafe { PrintWindow(hwnd, win_dc.0, PW_RENDERFULLCONTENT) }.as_bool() {
        return None;
    }

    let thumb =
        stretch_dc_to_thumbnail(win_dc.0, 0, 0, src_w as i32, src_h as i32, thumb_w, thumb_h)?;
    // Skip completely empty/black captures (some protected or exclusive fullscreen windows).
    if thumb
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .all(|&[r, g, b, _]| r == 0 && g == 0 && b == 0)
    {
        return None;
    }
    Some(thumb)
}

fn stretch_dc_to_thumbnail(
    src_dc: HDC,
    src_x: i32,
    src_y: i32,
    src_w: i32,
    src_h: i32,
    thumb_w: u32,
    thumb_h: u32,
) -> Option<CaptureThumbnail> {
    let mem_dc = MemDcGuard(unsafe { CreateCompatibleDC(Some(src_dc)) });
    if mem_dc.0.is_invalid() {
        return None;
    }
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: thumb_w as i32,
            // Negative height selects a top-down DIB so rows match RGBA image order.
            biHeight: -(thumb_h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let dib = unsafe { CreateDIBSection(Some(mem_dc.0), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
        .ok()?;
    if dib.is_invalid() || bits.is_null() {
        return None;
    }
    let prev = unsafe { SelectObject(mem_dc.0, dib.into()) };
    let _dib_guard = SelectedBitmapGuard {
        dc: mem_dc.0,
        prev,
        bitmap: dib,
    };

    unsafe {
        SetStretchBltMode(mem_dc.0, HALFTONE);
        let _ = SetBrushOrgEx(mem_dc.0, 0, 0, None);
        if !StretchBlt(
            mem_dc.0,
            0,
            0,
            thumb_w as i32,
            thumb_h as i32,
            Some(src_dc),
            src_x,
            src_y,
            src_w,
            src_h,
            SRCCOPY,
        )
        .as_bool()
        {
            return None;
        }
    }

    let len = thumb_w as usize * thumb_h as usize * 4;
    // SAFETY: `CreateDIBSection` allocated `thumb_w * thumb_h * 4` contiguous BGRA bytes.
    let bgra = unsafe { std::slice::from_raw_parts(bits.cast::<u8>(), len) };
    let mut rgba = Vec::with_capacity(len);
    for &[b, g, r, _] in bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    Some(CaptureThumbnail {
        width: thumb_w,
        height: thumb_h,
        rgba: Arc::from(rgba),
    })
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWMINNOACTIVE,
        SW_SHOWNOACTIVATE, ShowWindow, WS_EX_NOACTIVATE, WS_POPUP,
    };
    use windows::core::w;

    use super::*;
    use crate::CaptureRecv;

    /// A window far outside the desktop, so running the tests doesn't show it. Like any window,
    /// it belongs to the thread that created it and goes away with it.
    struct TestWindow(HWND);

    impl TestWindow {
        fn open() -> Self {
            // SAFETY: "STATIC" is a window class that always exists.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("entmoot capture test"),
                    WS_POPUP,
                    -20_000,
                    -20_000,
                    320,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
            }
            .expect("a test window should open");
            let window = Self(hwnd);
            window.show(SW_SHOWNOACTIVATE);
            window
        }

        fn show(&self, how: SHOW_WINDOW_CMD) {
            // SAFETY: Accepts any window handle.
            let _ = unsafe { ShowWindow(self.0, how) };
        }

        fn destroy(&self) {
            // SAFETY: Called on the thread that created the window.
            unsafe { DestroyWindow(self.0) }.expect("the test window should close");
        }
    }

    #[test]
    fn a_window_counts_as_closed_once_destroyed_or_hidden_for_a_while() {
        let window = TestWindow::open();
        let mut watch = WindowWatch::new(window.0);
        let start = Instant::now();
        let mut closed_at = |secs| watch.is_closed(start + Duration::from_secs(secs));
        assert!(!closed_at(0));

        window.show(SW_SHOWMINNOACTIVE);
        assert!(!closed_at(1) && !closed_at(100), "minimized is still open");

        window.show(SW_HIDE);
        assert!(!closed_at(101) && !closed_at(103), "maybe back in a moment");
        window.show(SW_SHOWNOACTIVATE);
        assert!(!closed_at(105), "it came back");
        window.show(SW_HIDE);
        assert!(!closed_at(106), "the wait starts over");
        assert!(closed_at(109), "an app that closed to the tray");

        window.show(SW_SHOWNOACTIVATE);
        assert!(!closed_at(110));
        window.destroy();
        assert!(closed_at(111), "a destroyed window is closed at once");
    }

    #[test]
    fn capture_ends_when_its_window_is_destroyed() {
        let Ok(gpu) = GpuDevice::create() else {
            return; // Headless CI runner without a GPU.
        };
        keep_com_apartment_alive();
        let window = TestWindow::open();
        let target = CaptureTargetInfo {
            id: format!("window:{}", window.0.0 as usize),
            name: "test".into(),
            kind: CaptureSourceKind::Window,
            width: 320,
            height: 240,
            process_id: None,
        };
        let slot = LatestCaptureSlot::new();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (thread_slot, thread_stop) = (slot.clone(), Arc::clone(&stop_flag));
        let capture = thread::spawn(move || {
            run_wgc_loop(target, false, 60, gpu, thread_slot, thread_stop, ready_tx);
        });
        if ready_rx.recv().is_ok_and(|ready| ready.is_err()) {
            return; // No Windows Graphics Capture here.
        }

        let closed_within = |timeout: Duration| {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if matches!(
                    slot.recv_timeout(Duration::from_millis(20)),
                    CaptureRecv::Closed
                ) {
                    return true;
                }
            }
            false
        };
        assert!(!closed_within(Duration::from_millis(300)));
        window.destroy();
        let closed = closed_within(Duration::from_secs(3));
        stop_flag.store(true, Ordering::Relaxed);
        capture.join().expect("the capture thread should not panic");
        assert!(closed, "the capture must end with its window");
    }

    #[test]
    fn monitor_thumbnails_capture_non_empty_rgba() {
        let targets = list_capture_targets().expect("list_capture_targets should succeed");
        let monitors: Vec<_> = targets
            .into_iter()
            .filter(|t| t.kind == CaptureSourceKind::Monitor)
            .collect();
        if monitors.is_empty() {
            // Headless CI runner without displays.
            return;
        }
        let thumbs = capture_target_thumbnails(&monitors, 320, 180);
        assert_eq!(
            thumbs.len(),
            monitors.len(),
            "every monitor should produce a preview thumbnail"
        );
        for mon in &monitors {
            let thumb = thumbs.get(&mon.id).expect("monitor thumbnail missing");
            assert!(thumb.width > 0 && thumb.width <= 320);
            assert!(thumb.height > 0 && thumb.height <= 180);
            assert_eq!(
                thumb.rgba.len(),
                thumb.width as usize * thumb.height as usize * 4
            );
        }
    }
}
