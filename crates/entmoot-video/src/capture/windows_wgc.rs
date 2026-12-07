//! Windows screen & window capture via Windows Graphics Capture (WGC) and D3D11 staging copy.
//!
//! Note: Windows-only code is not compiled on Linux hosts; changes here should be verified on a
//! Windows toolchain before release.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{info, warn};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible,
};
use windows::core::{HSTRING, Interface};

use super::{
    CaptureConfig, CaptureError, CaptureSessionInfo, CaptureSourceKind, CaptureStopHandle,
    CaptureTargetInfo, LatestCaptureSlot, ScreenCaptureStream, normalize_even_dimensions,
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
            list.push(CaptureTargetInfo {
                id: format!("monitor:{}", hmon.0 as usize),
                name: format!("Display {dev_name} ({width}x{height})"),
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
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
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
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(enum_monitor_cb),
            LPARAM(list_ptr),
        );
        let _ = EnumWindows(Some(enum_window_cb), LPARAM(list_ptr));
    }

    Ok(targets)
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

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(u32, u32), String>>(1);

    let thread = thread::Builder::new()
        .name("entmoot-wgc-cap".to_string())
        .spawn(move || {
            run_wgc_loop(
                target_clone,
                include_cursor,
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

fn run_wgc_loop(
    target: CaptureTargetInfo,
    include_cursor: bool,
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
                None,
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

        let started_at = Instant::now();
        let cb_slot = slot.clone();
        let cb_stop = Arc::clone(&stop_flag);
        let cb_device = d3d_device.clone();
        let cb_ctx = d3d_ctx.clone();
        let staging_cache = std::sync::Mutex::new(Option::<(u32, u32, ID3D11Texture2D)>::None);

        let _token = frame_pool
            .FrameArrived(&TypedEventHandler::new(
                move |pool: &Option<Direct3D11CaptureFramePool>, _| {
                    if cb_stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let Some(pool) = pool else { return Ok(()) };
                    let Ok(frame) = pool.TryGetNextFrame() else {
                        return Ok(());
                    };
                    let Ok(surface) = frame.Surface() else {
                        return Ok(());
                    };
                    let Ok(access) = surface.cast::<IDirect3DDxgiInterfaceAccess>() else {
                        return Ok(());
                    };
                    let Ok(src_tex) = (unsafe { access.GetInterface::<ID3D11Texture2D>() }) else {
                        return Ok(());
                    };

                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { src_tex.GetDesc(&mut desc) };
                    let Some((w, h)) = normalize_even_dimensions(desc.Width, desc.Height) else {
                        return Ok(());
                    };

                    let Ok(mut cache) = staging_cache.lock() else {
                        return Ok(());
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
                        if unsafe { cb_device.CreateTexture2D(&staging_desc, None, Some(&mut tex)) }
                            .is_err()
                        {
                            return Ok(());
                        }
                        if let Some(tex) = tex {
                            *cache = Some((desc.Width, desc.Height, tex));
                        }
                    }

                    let Some((_, _, ref staging)) = *cache else {
                        return Ok(());
                    };
                    unsafe { cb_ctx.CopyResource(staging, &src_tex) };

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    if unsafe { cb_ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
                        .is_ok()
                    {
                        let row_bytes = w as usize * 4;
                        let src_pitch = mapped.RowPitch as usize;
                        let mut bgra = vec![0u8; row_bytes * h as usize];
                        if src_pitch >= row_bytes && !mapped.pData.is_null() {
                            for y in 0..h as usize {
                                // SAFETY: Mapped staging texture contains at least `h * src_pitch` bytes.
                                let src_row = unsafe {
                                    std::slice::from_raw_parts(
                                        mapped.pData.cast::<u8>().add(y * src_pitch),
                                        row_bytes,
                                    )
                                };
                                bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
                            }
                            cb_slot.push(VideoFrame {
                                width: w,
                                height: h,
                                format: PixelFormat::Bgra,
                                pts_us: started_at.elapsed().as_micros() as u64,
                                planes: vec![bgra],
                                strides: vec![row_bytes],
                            });
                        }
                        unsafe { cb_ctx.Unmap(staging, 0) };
                    }
                    Ok(())
                },
            ))
            .map_err(|e| format!("FrameArrived registration failed: {e}"))?;

        session
            .StartCapture()
            .map_err(|e| format!("StartCapture failed: {e}"))?;
        let _ = HSTRING::new();
        Ok((
            frame_pool,
            session,
            size.Width.max(2) as u32,
            size.Height.max(2) as u32,
        ))
    })();

    let (frame_pool, session, width, height) = match init {
        Ok(v) => {
            let _ = ready_tx.send(Ok((v.2, v.3)));
            v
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
    }

    let _ = session.Close();
    let _ = frame_pool.Close();
    slot.close();
    let _ = (width, height);
}
