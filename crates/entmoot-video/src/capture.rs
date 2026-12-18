//! OS-native screen, window, and webcam capture abstraction with latest-frame handoff.
//!
//! - **Linux (Wayland & X11)**: XDG Desktop Portal `ScreenCast` (`ashpd`) + PipeWire video stream
//!   for screen/window capture; XDG Desktop Portal `Camera` + PipeWire (with V4L2 fallback) for
//!   webcams.
//! - **Windows**: Windows Graphics Capture (WGC) over D3D11 for monitors/windows (with
//!   HWND → PID lookup for paired WASAPI Process Loopback audio), and Media Foundation
//!   (`IMFSourceReader`) for webcams.
//! - **Tests / Benchmarks**: In-memory [`LatestCaptureSlot`] + [`VideoCaptureStream::from_slot`]
//!   so pipelines can be exercised end-to-end without an interactive display portal or camera.

#[cfg(target_os = "linux")]
pub mod linux_portal;

#[cfg(target_os = "linux")]
pub mod linux_webcam;

#[cfg(target_os = "windows")]
pub mod windows_mf;

#[cfg(target_os = "windows")]
pub mod windows_wgc;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use thiserror::Error;

use crate::{GpuDevice, GpuFrame, VideoError, VideoFrame};

/// Category of an OS screen-capture target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CaptureSourceKind {
    /// Entire physical or virtual display monitor.
    Monitor,
    /// Specific application window.
    Window,
}

/// Metadata describing a selectable OS capture target (primarily populated on Windows WGC; on
/// Linux the XDG Desktop Portal presents its own native Wayland/X11 source picker dialog).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureTargetInfo {
    /// Backend-specific target identifier passed via [`CaptureConfig::source_id`].
    pub id: String,
    /// Human-readable display or window title.
    pub name: String,
    /// Whether this target is a monitor or an application window.
    pub kind: CaptureSourceKind,
    /// Target width in pixels (best-effort snapshot at enumeration time).
    pub width: u32,
    /// Target height in pixels (best-effort snapshot at enumeration time).
    pub height: u32,
    /// Owning process ID for window targets (enables auto-selecting paired per-app audio).
    pub process_id: Option<u32>,
}

/// Downscaled RGBA snapshot of a selectable capture target for the Share Screen picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureThumbnail {
    /// Thumbnail width in pixels.
    pub width: u32,
    /// Thumbnail height in pixels.
    pub height: u32,
    /// Tightly packed 8-bit `RGBA` pixel data (`width * height * 4` bytes).
    pub rgba: Arc<[u8]>,
}

/// Computes aspect-preserving thumbnail dimensions fitting inside `max_w × max_h`, never
/// upscaling above `src_w × src_h`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn fit_thumbnail_size(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return None;
    }
    let scale = (f64::from(max_w) / f64::from(src_w))
        .min(f64::from(max_h) / f64::from(src_h))
        .min(1.0);
    let w = ((f64::from(src_w) * scale).round() as u32).clamp(1, max_w);
    let h = ((f64::from(src_h) * scale).round() as u32).clamp(1, max_h);
    Some((w, h))
}

/// Configuration for starting an OS screen or window capture session.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// Desired capture frame rate (e.g. `30`, `60`, `120`).
    pub target_fps: u32,
    /// Whether the OS mouse cursor should be composited into captured frames.
    pub include_cursor: bool,
    /// Optional target ID from [`list_capture_targets`] (used on Windows WGC; ignored on Linux
    /// where the XDG Desktop Portal presents the native picker).
    pub source_id: Option<String>,
    /// Optional XDG Desktop Portal restore token for resuming a prior Linux selection.
    pub restore_token: Option<String>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            target_fps: 60,
            include_cursor: true,
            source_id: None,
            restore_token: None,
        }
    }
}

/// Metadata describing a selectable OS webcam device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebcamDeviceInfo {
    /// Backend-specific camera identifier passed via [`WebcamConfig::device_id`].
    pub id: String,
    /// Human-readable camera display name (e.g. `"Integrated Webcam"`).
    pub name: String,
}

/// Configuration for starting a native OS webcam capture session.
#[derive(Debug, Clone)]
pub struct WebcamConfig {
    /// Optional camera ID from [`list_webcam_devices`] (`None` = first available / default camera).
    pub device_id: Option<String>,
    /// Preferred capture width in pixels (default `1280`).
    pub target_width: u32,
    /// Preferred capture height in pixels (default `720`).
    pub target_height: u32,
    /// Preferred capture frame rate in fps (default `30`).
    pub target_fps: u32,
}

impl Default for WebcamConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            target_width: 1280,
            target_height: 720,
            target_fps: 30,
        }
    }
}

/// Metadata reported once a screen or webcam capture session has started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSessionInfo {
    /// Initial negotiated capture width in pixels (guaranteed even and `>= 2`).
    pub width: u32,
    /// Initial negotiated capture height in pixels (guaranteed even and `>= 2`).
    pub height: u32,
    /// Human-readable description of the captured display or window.
    pub source_label: String,
    /// Owning process ID when capturing a single window on platforms that expose it.
    pub process_id: Option<u32>,
    /// Optional portal restore token returned by XDG Desktop Portal.
    pub restore_token: Option<String>,
}

/// Errors returned while enumerating capture devices or opening an OS video capture stream.
#[derive(Debug, Error)]
pub enum CaptureError {
    /// User dismissed or cancelled the OS screen/window or camera permission dialog.
    #[error("capture selection was cancelled by the user")]
    Cancelled,
    /// No webcam hardware device is currently available on the system.
    #[error("no webcam device found")]
    NoCameraFound,
    /// Desktop portal negotiation failed (e.g. missing `xdg-desktop-portal`).
    #[error("desktop portal error: {0}")]
    Portal(String),
    /// Native compositor, PipeWire, V4L2, WGC, or Media Foundation capture backend failed.
    #[error("video capture backend error: {0}")]
    Backend(String),
    /// Current target OS does not have a native capture backend implemented.
    #[error("video capture is not supported on this platform")]
    UnsupportedPlatform,
}

/// A captured frame, in CPU memory or still on the GPU that captured it.
#[derive(Debug, Clone)]
pub enum CapturedFrame {
    /// Frame in CPU memory (webcams, and screen capture outside Windows).
    Cpu(VideoFrame),
    /// Frame in GPU memory (Windows screen capture).
    Gpu(GpuFrame),
}

impl CapturedFrame {
    /// Frame width in pixels.
    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu(frame) => frame.width,
            Self::Gpu(frame) => frame.width(),
        }
    }

    /// Frame height in pixels.
    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu(frame) => frame.height,
            Self::Gpu(frame) => frame.height(),
        }
    }

    /// Presentation timestamp in microseconds.
    pub fn pts_us(&self) -> u64 {
        match self {
            Self::Cpu(frame) => frame.pts_us,
            Self::Gpu(frame) => frame.pts_us(),
        }
    }

    /// The same frame with another presentation timestamp, e.g. to encode it once more.
    pub fn with_pts_us(mut self, pts_us: u64) -> Self {
        match &mut self {
            Self::Cpu(frame) => frame.pts_us = pts_us,
            Self::Gpu(frame) => frame.set_pts_us(pts_us),
        }
        self
    }

    /// The frame in CPU memory, copied there first if it is on the GPU.
    ///
    /// # Errors
    /// [`VideoError::Gpu`] if that copy fails.
    pub fn to_cpu(&self) -> Result<Cow<'_, VideoFrame>, VideoError> {
        match self {
            Self::Cpu(frame) => Ok(Cow::Borrowed(frame)),
            Self::Gpu(frame) => frame.download_bgra().map(Cow::Owned),
        }
    }
}

impl From<VideoFrame> for CapturedFrame {
    fn from(frame: VideoFrame) -> Self {
        Self::Cpu(frame)
    }
}

impl From<GpuFrame> for CapturedFrame {
    fn from(frame: GpuFrame) -> Self {
        Self::Gpu(frame)
    }
}

/// Outcome of waiting for the newest captured frame on [`ScreenCaptureStream::recv_frame_timeout`].
#[derive(Debug)]
pub enum CaptureRecv {
    /// Fresh frame delivered by the OS capture backend.
    Frame(CapturedFrame),
    /// No new frame arrived before the timeout (normal on damage-driven compositors when static).
    Timeout,
    /// Underlying capture stream stopped (window closed, portal revoked, or backend error).
    Closed,
}

/// Internal lifecycle guard that stops the OS capture thread and portal session on drop.
pub trait CaptureStopHandle: Send {}

struct LatestSlotState {
    latest: Option<CapturedFrame>,
    closed: bool,
    dropped_frames: u64,
}

/// Single-slot latest-frame handoff between an OS capture thread and the video encoder thread.
///
/// Overwriting an unread frame drops the stale frame (outside the mutex) so live screen streaming
/// never builds up capture queue latency.
#[derive(Clone)]
pub struct LatestCaptureSlot {
    inner: Arc<(Mutex<LatestSlotState>, Condvar)>,
}

impl Default for LatestCaptureSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl LatestCaptureSlot {
    /// Creates an empty open [`LatestCaptureSlot`].
    pub fn new() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(LatestSlotState {
                    latest: None,
                    closed: false,
                    dropped_frames: 0,
                }),
                Condvar::new(),
            )),
        }
    }

    /// Publishes the newest captured frame, displacing any older unread frame without holding the
    /// lock during deallocation.
    pub fn push(&self, frame: impl Into<CapturedFrame>) {
        let frame = frame.into();
        let displaced = {
            let Ok(mut guard) = self.inner.0.lock() else {
                return;
            };
            if guard.closed {
                return;
            }
            let prev = guard.latest.replace(frame);
            if prev.is_some() {
                guard.dropped_frames = guard.dropped_frames.saturating_add(1);
            }
            self.inner.1.notify_one();
            prev
        };
        drop(displaced);
    }

    /// Counts a captured frame that had to be thrown away before it could be published.
    #[cfg(target_os = "windows")]
    pub(crate) fn record_dropped_frame(&self) {
        if let Ok(mut guard) = self.inner.0.lock() {
            guard.dropped_frames = guard.dropped_frames.saturating_add(1);
        }
    }

    /// Marks the capture stream closed and wakes any waiting encoder thread.
    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.0.lock() {
            guard.closed = true;
            self.inner.1.notify_all();
        }
    }

    /// Waits up to `timeout` for the newest captured frame.
    pub fn recv_timeout(&self, timeout: Duration) -> CaptureRecv {
        let Ok(mut guard) = self.inner.0.lock() else {
            return CaptureRecv::Closed;
        };
        if let Some(frame) = guard.latest.take() {
            return CaptureRecv::Frame(frame);
        }
        if guard.closed {
            return CaptureRecv::Closed;
        }
        let Ok((mut guard, _)) = self.inner.1.wait_timeout(guard, timeout) else {
            return CaptureRecv::Closed;
        };
        if let Some(frame) = guard.latest.take() {
            CaptureRecv::Frame(frame)
        } else if guard.closed {
            CaptureRecv::Closed
        } else {
            CaptureRecv::Timeout
        }
    }

    /// Number of captured frames thrown away, mostly overwritten before the encoder could
    /// consume them.
    pub fn dropped_frames(&self) -> u64 {
        self.inner
            .0
            .lock()
            .map(|g| g.dropped_frames)
            .unwrap_or_default()
    }
}

/// Active screen, window, or webcam capture session delivering [`CapturedFrame`]s.
///
/// Dropping [`VideoCaptureStream`] cleanly stops the OS capture worker and releases any active
/// portal or camera session.
pub struct VideoCaptureStream {
    info: CaptureSessionInfo,
    slot: LatestCaptureSlot,
    gpu_device: Option<GpuDevice>,
    _stop: Box<dyn CaptureStopHandle>,
}

/// Type alias kept for screen-capture callers; both screen and webcam capture return
/// [`VideoCaptureStream`].
pub type ScreenCaptureStream = VideoCaptureStream;

impl VideoCaptureStream {
    /// Constructs a [`VideoCaptureStream`] from an already-initialized [`LatestCaptureSlot`] and
    /// stop guard (also used for synthetic capture streams in tests and benchmarks).
    pub fn from_slot(
        info: CaptureSessionInfo,
        slot: LatestCaptureSlot,
        stop: Box<dyn CaptureStopHandle>,
    ) -> Self {
        Self {
            info,
            slot,
            gpu_device: None,
            _stop: stop,
        }
    }

    /// Records the GPU that the stream's [`CapturedFrame::Gpu`] frames live on.
    #[cfg(target_os = "windows")]
    pub(crate) fn with_gpu_device(mut self, device: GpuDevice) -> Self {
        self.gpu_device = Some(device);
        self
    }

    /// The GPU that captured frames stay on, for opening an encoder that reads them there
    /// ([`FfmpegVideoEncoder::open_with_device`](crate::FfmpegVideoEncoder::open_with_device)).
    /// `None` if this stream delivers its frames in CPU memory.
    pub fn gpu_device(&self) -> Option<&GpuDevice> {
        self.gpu_device.as_ref()
    }

    /// Returns metadata about the active capture source (dimensions, label, optional PID).
    pub fn info(&self) -> &CaptureSessionInfo {
        &self.info
    }

    /// Waits up to `timeout` for the newest captured frame.
    pub fn recv_frame_timeout(&self, timeout: Duration) -> CaptureRecv {
        self.slot.recv_timeout(timeout)
    }

    /// Cumulative number of captured frames overwritten before the encoder consumed them.
    pub fn dropped_frames(&self) -> u64 {
        self.slot.dropped_frames()
    }

    /// Stops the capture stream immediately.
    pub fn stop(self) {
        self.slot.close();
        drop(self);
    }
}

/// Rounds raw compositor dimensions down to valid even `>= 2` dimensions for YUV 4:2:0 encoding.
pub(crate) fn normalize_even_dimensions(width: u32, height: u32) -> Option<(u32, u32)> {
    let w = width & !1;
    let h = height & !1;
    if w >= 2 && h >= 2 { Some((w, h)) } else { None }
}

/// Enumerates selectable capture targets on platforms with direct target selection (Windows WGC).
///
/// On Linux, returns an empty list because the XDG Desktop Portal displays the native Wayland/X11
/// screen & window picker when [`start_screen_capture`] is called.
pub fn list_capture_targets() -> Result<Vec<CaptureTargetInfo>, CaptureError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Vec::new())
    }
    #[cfg(target_os = "windows")]
    {
        windows_wgc::list_capture_targets()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(CaptureError::UnsupportedPlatform)
    }
}

/// Captures small RGBA preview thumbnails for `targets` fitting within `max_width × max_height`,
/// keyed by [`CaptureTargetInfo::id`].
///
/// Best-effort: targets that are minimized, closed, or refuse capture are omitted. On Linux this
/// returns an empty map because the XDG Desktop Portal renders its own native previews.
pub fn capture_target_thumbnails(
    targets: &[CaptureTargetInfo],
    max_width: u32,
    max_height: u32,
) -> HashMap<String, CaptureThumbnail> {
    #[cfg(target_os = "windows")]
    {
        windows_wgc::capture_target_thumbnails(targets, max_width, max_height)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (targets, max_width, max_height);
        HashMap::new()
    }
}

/// Starts a native OS screen or window capture session.
///
/// Must be called from within a Tokio runtime.
pub async fn start_screen_capture(cfg: CaptureConfig) -> Result<VideoCaptureStream, CaptureError> {
    #[cfg(target_os = "linux")]
    {
        linux_portal::start_screen_capture(cfg).await
    }
    #[cfg(target_os = "windows")]
    {
        // Starting waits up to seconds for the capture thread, which mustn't hold up a runtime
        // worker.
        tokio::task::spawn_blocking(move || windows_wgc::start_screen_capture(cfg))
            .await
            .map_err(|e| {
                CaptureError::Backend(format!("screen capture startup task failed: {e}"))
            })?
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = cfg;
        Err(CaptureError::UnsupportedPlatform)
    }
}

/// Enumerates available webcam devices on the host OS.
///
/// - **Windows**: Queries Media Foundation video capture devices (`MFEnumDeviceSources`).
/// - **Linux**: Queries PipeWire `Video/Source` nodes, falling back to V4L2 `/dev/video*`
///   capture nodes when PipeWire is unavailable or exposes no cameras.
pub fn list_webcam_devices() -> Result<Vec<WebcamDeviceInfo>, CaptureError> {
    #[cfg(target_os = "linux")]
    {
        linux_webcam::list_webcam_devices()
    }
    #[cfg(target_os = "windows")]
    {
        windows_mf::list_webcam_devices()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(CaptureError::UnsupportedPlatform)
    }
}

/// Starts a native OS webcam capture session.
///
/// - **Windows**: Opens the selected (or first) camera with Media Foundation `IMFSourceReader`.
/// - **Linux**: Uses the XDG Desktop Portal `Camera` interface + PipeWire stream, falling back
///   to direct PipeWire or V4L2 when no camera portal is present (user cancellation is respected).
///
/// Must be called from within a Tokio runtime.
pub async fn start_webcam_capture(cfg: WebcamConfig) -> Result<VideoCaptureStream, CaptureError> {
    #[cfg(target_os = "linux")]
    {
        linux_webcam::start_webcam_capture(cfg).await
    }
    #[cfg(target_os = "windows")]
    {
        // As for screen capture: starting waits up to seconds for the camera.
        tokio::task::spawn_blocking(move || windows_mf::start_webcam_capture(cfg))
            .await
            .map_err(|e| CaptureError::Backend(format!("webcam startup task failed: {e}")))?
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = cfg;
        Err(CaptureError::UnsupportedPlatform)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyStop;
    impl CaptureStopHandle for DummyStop {}

    #[test]
    fn latest_capture_slot_drops_stale_frame_and_delivers_newest() {
        let slot = LatestCaptureSlot::new();
        let f1 = VideoFrame::new_bgra(16, 16, 100);
        let f2 = VideoFrame::new_bgra(16, 16, 200);
        slot.push(f1);
        slot.push(f2);
        assert_eq!(slot.dropped_frames(), 1);

        match slot.recv_timeout(Duration::from_millis(50)) {
            CaptureRecv::Frame(frame) => assert_eq!(frame.pts_us(), 200),
            other => panic!("expected newest frame, got {other:?}"),
        }

        let stream = ScreenCaptureStream::from_slot(
            CaptureSessionInfo {
                width: 16,
                height: 16,
                source_label: "Synthetic".into(),
                process_id: None,
                restore_token: None,
            },
            slot.clone(),
            Box::new(DummyStop),
        );
        assert!(matches!(
            stream.recv_frame_timeout(Duration::from_millis(5)),
            CaptureRecv::Timeout
        ));
        slot.close();
        assert!(matches!(
            stream.recv_frame_timeout(Duration::from_millis(5)),
            CaptureRecv::Closed
        ));
    }

    #[test]
    fn normalize_even_dimensions_truncates_odd_window_sizes() {
        assert_eq!(normalize_even_dimensions(1201, 799), Some((1200, 798)));
        assert_eq!(normalize_even_dimensions(1920, 1080), Some((1920, 1080)));
        assert_eq!(normalize_even_dimensions(1, 100), None);
    }

    #[test]
    fn fit_thumbnail_size_preserves_aspect_without_upscaling() {
        assert_eq!(fit_thumbnail_size(2560, 1440, 320, 180), Some((320, 180)));
        assert_eq!(fit_thumbnail_size(1440, 2560, 320, 180), Some((101, 180)));
        assert_eq!(fit_thumbnail_size(200, 100, 320, 180), Some((200, 100)));
        assert_eq!(fit_thumbnail_size(0, 100, 320, 180), None);
    }
}
