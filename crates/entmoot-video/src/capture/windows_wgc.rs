//! Windows screen & window capture via Windows Graphics Capture (WGC) and D3D11 staging copy.
//!
//! Note: Windows-only code is not compiled on Linux hosts; changes here should be verified on a
//! Windows toolchain before release.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HALFTONE, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFOEXW, ReleaseDC, SRCCOPY,
    SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, Ref};

use super::{
    CaptureConfig, CaptureError, CaptureSessionInfo, CaptureSourceKind, CaptureStopHandle,
    CaptureTargetInfo, CaptureThumbnail, LatestCaptureSlot, ScreenCaptureStream,
    fit_thumbnail_size, normalize_even_dimensions,
};
use crate::{PixelFormat, VideoFrame};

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
    ))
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

fn run_wgc_loop(
    target: CaptureTargetInfo,
    include_cursor: bool,
    target_fps: u32,
    slot: LatestCaptureSlot,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<(u32, u32), String>>,
) {
    let init = (|| -> Result<_, String> {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }

        let mut d3d_device: Option<ID3D11Device> = None;
        let mut d3d_ctx: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                Some(&mut d3d_ctx),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
        }
        let d3d_device = d3d_device.ok_or("D3D11 device missing")?;
        let d3d_ctx = d3d_ctx.ok_or("D3D11 context missing")?;

        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| format!("IDXGIDevice cast failed: {e}"))?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?;
        let winrt_device: windows::Graphics::DirectX::Direct3D11::IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| format!("IDirect3DDevice cast failed: {e}"))?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;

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
            unsafe { interop.CreateForWindow(HWND(ptr_val as *mut _)) }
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

        let started_at = Instant::now();
        let cb_slot = slot.clone();
        let cb_stop = Arc::clone(&stop_flag);
        let cb_device = d3d_device.clone();
        let cb_ctx = d3d_ctx.clone();
        let staging_cache = Mutex::new(Option::<(u32, u32, ID3D11Texture2D)>::None);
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
                    copy_frame_to_slot(
                        &frame,
                        content,
                        &cb_device,
                        &cb_ctx,
                        &staging_cache,
                        &cb_slot,
                        started_at,
                    );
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
            size.Width.max(2) as u32,
            size.Height.max(2) as u32,
        ))
    })();

    let (frame_pool, session, winrt_device, pending_resize) = match init {
        Ok((pool, session, device, pending, width, height)) => {
            let _ = ready_tx.send(Ok((width, height)));
            (pool, session, device, pending)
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

/// Copies a captured WGC frame through a CPU-readable staging texture into `slot`, cropped to
/// the target's `content` size (the surface can be larger while the frame pool catches up with
/// a resize).
fn copy_frame_to_slot(
    frame: &Direct3D11CaptureFrame,
    content: SizeInt32,
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    staging_cache: &Mutex<Option<(u32, u32, ID3D11Texture2D)>>,
    slot: &LatestCaptureSlot,
    started_at: Instant,
) {
    let Ok(surface) = frame.Surface() else {
        return;
    };
    let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
        return;
    };
    let Ok(src_tex) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
        return;
    };

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };
    let visible_w = desc.Width.min(content.Width.max(0) as u32);
    let visible_h = desc.Height.min(content.Height.max(0) as u32);
    let Some((w, h)) = normalize_even_dimensions(visible_w, visible_h) else {
        return;
    };

    let Ok(mut cache) = staging_cache.lock() else {
        return;
    };
    let needs_new = cache
        .as_ref()
        .is_none_or(|(cw, ch, _)| *cw != desc.Width || *ch != desc.Height);
    if needs_new {
        let mut staging_desc = desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;
        let mut tex: Option<ID3D11Texture2D> = None;
        if unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut tex)) }.is_err() {
            return;
        }
        if let Some(tex) = tex {
            *cache = Some((desc.Width, desc.Height, tex));
        }
    }

    let Some((_, _, ref staging)) = *cache else {
        return;
    };
    unsafe { ctx.CopyResource(staging, &src_tex) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    if unsafe { ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_err() {
        return;
    }
    let row_bytes = w as usize * 4;
    let src_pitch = mapped.RowPitch as usize;
    if src_pitch >= row_bytes && !mapped.pData.is_null() {
        // Filled row by row rather than zeroed first: a 1440p frame is 14.7 MB, and this runs
        // for every captured frame.
        let mut bgra = Vec::with_capacity(row_bytes * h as usize);
        for y in 0..h as usize {
            // SAFETY: The mapped staging texture holds `desc.Height >= h` rows of `src_pitch`
            // bytes, and `row_bytes <= src_pitch`.
            let src_row = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(y * src_pitch), row_bytes)
            };
            bgra.extend_from_slice(src_row);
        }
        slot.push(VideoFrame {
            width: w,
            height: h,
            format: PixelFormat::Bgra,
            pts_us: started_at.elapsed().as_micros() as u64,
            planes: vec![bgra],
            strides: vec![row_bytes],
        });
    }
    unsafe { ctx.Unmap(staging, 0) };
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
    use super::*;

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
