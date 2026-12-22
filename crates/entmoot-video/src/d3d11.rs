//! Direct3D 11 side of the zero-copy screen-share path (Windows): captured frames that stay in
//! GPU memory, their conversion to NV12 by the GPU's video processor, and the FFmpeg frame pool
//! that hardware encoders read from.
//!
//! The capture callback, the encode thread, the preview thread and FFmpeg all use the device's
//! one immediate context. Multithread protection serializes their calls, and the GPU runs the
//! resulting commands in order, so a texture is never overwritten before an earlier command has
//! read it. Nothing here blocks inside such a call: readbacks poll, so a waiting preview can't
//! hold up capture or encoding.

use std::ffi::{c_int, c_void};
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fmt, slice, thread};

use tracing::warn;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::core::Interface;

use crate::ffi::{AvBufferRef, AvFrame, check_av, raw};
use crate::{PixelFormat, VideoError, VideoFrame};

/// Most capture textures alive at once, created as they are needed. A share uses up to 6: one
/// waiting in the capture slot, one being paced or encoded, the last encoded one (kept for
/// keyframes of a static screen), two with the preview worker, and the one being captured.
const MAX_POOLED_TEXTURES: usize = 8;

/// Longest wait for the GPU to finish a readback before giving up on the frame.
const READBACK_TIMEOUT: Duration = Duration::from_secs(1);

/// Wraps a failed Direct3D call as a [`VideoError`].
fn gpu_error(context: &'static str) -> impl FnOnce(windows::core::Error) -> VideoError {
    move |e| VideoError::Gpu {
        context,
        message: e.to_string(),
    }
}

/// A Direct3D 11 device shared by a capture session, its encoder and its preview, so frames can
/// pass between them without leaving GPU memory. Clones refer to the same device.
#[derive(Clone)]
pub struct GpuDevice {
    inner: Arc<DeviceInner>,
}

struct DeviceInner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// `None` if the driver has no video support; frames can then only be read back.
    video: Option<(ID3D11VideoDevice, ID3D11VideoContext1)>,
    /// Reused by [`GpuFrame::download_bgra`].
    bgra_staging: Mutex<Option<ID3D11Texture2D>>,
}

impl fmt::Debug for GpuDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuDevice")
            .field("video", &self.inner.video.is_some())
            .finish_non_exhaustive()
    }
}

impl GpuDevice {
    /// Creates a device on the default hardware adapter.
    pub(crate) fn create() -> Result<Self, VideoError> {
        let with_video = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let (device, context) = create_device(with_video).or_else(|e| {
            warn!(error = %e, "GPU device has no video support; screen frames go through the CPU");
            create_device(D3D11_CREATE_DEVICE_BGRA_SUPPORT)
        })?;
        let multithread: ID3D11Multithread = context
            .cast()
            .map_err(gpu_error("ID3D11Multithread cast"))?;
        // SAFETY: `multithread` is a valid interface of the context just created.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        let video = device.cast().ok().zip(context.cast().ok());
        Ok(Self {
            inner: Arc::new(DeviceInner {
                device,
                context,
                video,
                bgra_staging: Mutex::new(None),
            }),
        })
    }

    /// The underlying device, e.g. for a capture session to render into.
    pub(crate) fn d3d_device(&self) -> &ID3D11Device {
        &self.inner.device
    }

    fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn create_texture(
        &self,
        format: DXGI_FORMAT,
        (width, height): (u32, u32),
        kind: TextureKind,
    ) -> Result<ID3D11Texture2D, VideoError> {
        let (usage, bind_flags, cpu_access) = match kind {
            TextureKind::Render => (
                D3D11_USAGE_DEFAULT,
                (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                0,
            ),
            TextureKind::Staging => (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32),
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind_flags,
            CPUAccessFlags: cpu_access,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` describes a single-mip texture and `texture` is a valid out-pointer.
        unsafe {
            self.inner
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
        }
        .map_err(gpu_error("CreateTexture2D"))?;
        texture.ok_or(VideoError::Allocation("ID3D11Texture2D"))
    }

    /// Maps `staging` for reading once the GPU has finished the copy into it, and passes the
    /// mapped memory to `read`.
    ///
    /// Polls instead of blocking in `Map`, which would hold the context's lock for as long as
    /// the GPU is busy and stall capture and encoding with it.
    fn read_staging<T>(
        &self,
        staging: &ID3D11Texture2D,
        read: impl FnOnce(&D3D11_MAPPED_SUBRESOURCE) -> T,
    ) -> Result<T, VideoError> {
        let context = &self.inner.context;
        let deadline = Instant::now() + READBACK_TIMEOUT;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a CPU-readable texture of this device. It stays mapped only
        // until the matching `Unmap` below.
        unsafe {
            context.Flush();
            let flags = D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32;
            while let Err(e) = context.Map(staging, 0, D3D11_MAP_READ, flags, Some(&mut mapped)) {
                if e.code() != DXGI_ERROR_WAS_STILL_DRAWING || Instant::now() >= deadline {
                    return Err(gpu_error("Map")(e));
                }
                thread::sleep(Duration::from_micros(500));
            }
            let out = read(&mapped);
            context.Unmap(staging, 0);
            Ok(out)
        }
    }

    /// Whether this device has a Direct3D 11 video processor for GPU BGRA-to-NV12 conversion.
    pub(crate) fn has_video_processor(&self) -> bool {
        self.inner.video.is_some()
    }

    /// Creates the FFmpeg frame pool that makes an encoder read `width` × `height` NV12 textures
    /// of this device.
    pub(crate) fn create_nv12_frames(
        &self,
        width: u32,
        height: u32,
    ) -> Result<AvBufferRef, VideoError> {
        if self.inner.video.is_none() {
            return Err(VideoError::InvalidConfig("GPU has no video processor"));
        }
        // SAFETY: FFmpeg allocates both contexts (`hwctx` included) before they are filled in
        // here and initialized. It takes over the device reference and releases it with the
        // device context, whether or not initialization succeeds; the frame pool keeps that
        // context alive.
        unsafe {
            let device = AvBufferRef::from_raw(raw::av_hwdevice_ctx_alloc(
                raw::AVHWDeviceType_AV_HWDEVICE_TYPE_D3D11VA,
            ))?;
            let device_ctx = (*device.as_ptr()).data.cast::<raw::AVHWDeviceContext>();
            let d3d_device = (*device_ctx).hwctx.cast::<AvD3d11DeviceContextPrefix>();
            (*d3d_device).device = self.inner.device.clone().into_raw();
            check_av(
                raw::av_hwdevice_ctx_init(device.as_ptr()),
                "av_hwdevice_ctx_init",
            )?;

            let frames = AvBufferRef::from_raw(raw::av_hwframe_ctx_alloc(device.as_ptr()))?;
            let frames_ctx = (*frames.as_ptr()).data.cast::<raw::AVHWFramesContext>();
            (*frames_ctx).format = raw::AVPixelFormat_AV_PIX_FMT_D3D11;
            (*frames_ctx).sw_format = raw::AVPixelFormat_AV_PIX_FMT_NV12;
            (*frames_ctx).width = width as c_int;
            (*frames_ctx).height = height as c_int;
            // Separate textures, allocated as they are needed. A fixed pool is one array
            // texture, and AMD's driver refuses NV12 arrays of more than a few slices.
            (*frames_ctx).initial_pool_size = 0;
            let d3d_frames = (*frames_ctx).hwctx.cast::<AvD3d11FramesContextPrefix>();
            // The video processor writes to its output as a render target.
            (*d3d_frames).bind_flags = D3D11_BIND_RENDER_TARGET.0 as u32;
            check_av(
                raw::av_hwframe_ctx_init(frames.as_ptr()),
                "av_hwframe_ctx_init",
            )?;
            Ok(frames)
        }
    }
}

/// First field of FFmpeg's `AVD3D11VADeviceContext` (`libavutil/hwcontext_d3d11va.h`), declared
/// here so the bindings don't need the Windows SDK headers. Only used through a pointer to the
/// struct FFmpeg allocated, so the fields after it don't matter.
#[repr(C)]
struct AvD3d11DeviceContextPrefix {
    device: *mut c_void,
}

/// First fields of FFmpeg's `AVD3D11VAFramesContext`; see [`AvD3d11DeviceContextPrefix`].
#[repr(C)]
struct AvD3d11FramesContextPrefix {
    _texture: *mut c_void,
    bind_flags: u32,
}

#[derive(Clone, Copy)]
enum TextureKind {
    /// Lives in GPU memory; the video processor can read and write it.
    Render,
    /// Readable by the CPU.
    Staging,
}

fn create_device(
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext), VideoError> {
    let mut device = None;
    let mut context = None;
    // SAFETY: Both out-pointers are valid for the call.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(gpu_error("D3D11CreateDevice"))?;
    device
        .zip(context)
        .ok_or(VideoError::Allocation("ID3D11Device"))
}

/// A captured BGRA frame in GPU memory. Clones share the texture, which is reused for a later
/// frame once all of them are gone.
#[derive(Clone)]
pub struct GpuFrame {
    device: GpuDevice,
    texture: Arc<ID3D11Texture2D>,
    width: u32,
    height: u32,
    pts_us: u64,
}

impl fmt::Debug for GpuFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pts_us", &self.pts_us)
            .finish_non_exhaustive()
    }
}

impl GpuFrame {
    /// Frame width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Presentation timestamp in microseconds.
    pub fn pts_us(&self) -> u64 {
        self.pts_us
    }

    pub(crate) fn set_pts_us(&mut self, pts_us: u64) {
        self.pts_us = pts_us;
    }

    pub(crate) fn device(&self) -> &GpuDevice {
        &self.device
    }

    /// The texture that holds the frame, and has its size.
    #[cfg(feature = "ffmpeg-rs")]
    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Copies the frame into CPU memory, for encoders that can't read GPU textures.
    ///
    /// # Errors
    /// [`VideoError::Gpu`] if the GPU refuses or doesn't finish the copy.
    pub fn download_bgra(&self) -> Result<VideoFrame, VideoError> {
        let inner = &self.device.inner;
        let size = (self.width, self.height);
        let mut cached = inner
            .bgra_staging
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let staging = match cached.take().filter(|t| texture_size(t) == size) {
            Some(staging) => staging,
            None => self.device.create_texture(
                DXGI_FORMAT_B8G8R8A8_UNORM,
                size,
                TextureKind::Staging,
            )?,
        };
        // SAFETY: Both textures belong to this device and have the same size and format.
        unsafe { inner.context.CopyResource(&staging, &*self.texture) };
        let row_bytes = self.width as usize * 4;
        let bgra = self.device.read_staging(&staging, |mapped| {
            let mut bgra = Vec::with_capacity(row_bytes * self.height as usize);
            // SAFETY: The mapped BGRA texture holds `height` rows of at least `row_bytes`.
            unsafe { append_rows(&mut bgra, mapped, 0, row_bytes, self.height as usize) };
            bgra
        })?;
        *cached = Some(staging);
        Ok(VideoFrame {
            width: self.width,
            height: self.height,
            format: PixelFormat::Bgra,
            pts_us: self.pts_us,
            planes: vec![bgra],
            strides: vec![row_bytes],
        })
    }
}

/// Appends `rows` rows of `row_bytes` bytes, from row `first_row` of the mapped texture on.
///
/// # Safety
/// `mapped` must be a mapped texture that has those rows, each at least `row_bytes` long.
unsafe fn append_rows(
    out: &mut Vec<u8>,
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    first_row: usize,
    row_bytes: usize,
    rows: usize,
) {
    let pitch = mapped.RowPitch as usize;
    for y in first_row..first_row + rows {
        // SAFETY: Guaranteed by the caller.
        let row =
            unsafe { slice::from_raw_parts(mapped.pData.cast::<u8>().add(y * pitch), row_bytes) };
        out.extend_from_slice(row);
    }
}

pub(crate) fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a valid out-pointer.
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let desc = texture_desc(texture);
    (desc.Width, desc.Height)
}

/// Textures that captured frames are copied into, each reused once no [`GpuFrame`] holds it.
///
/// The copy is needed because the capture session owns only a couple of surfaces and stops
/// delivering while they are all held.
pub(crate) struct TexturePool {
    device: GpuDevice,
    size: (u32, u32),
    textures: Vec<Arc<ID3D11Texture2D>>,
}

impl TexturePool {
    pub(crate) fn new(device: GpuDevice) -> Self {
        Self {
            device,
            size: (0, 0),
            textures: Vec::new(),
        }
    }

    /// Copies the top left `width` × `height` pixels of the BGRA texture `source`, which must be
    /// at least that large, into a new frame. Returns `None` if every texture is still in use.
    pub(crate) fn copy_frame(
        &mut self,
        source: &ID3D11Texture2D,
        width: u32,
        height: u32,
        pts_us: u64,
    ) -> Result<Option<GpuFrame>, VideoError> {
        let Some(texture) = self.acquire(width, height)? else {
            return Ok(None);
        };
        let visible = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        let context = &self.device.inner.context;
        // SAFETY: Both textures belong to this device and are BGRA, and the box lies within
        // both. Flushing submits the copy before the caller gives `source` back to the capture
        // session.
        unsafe {
            context.CopySubresourceRegion(&*texture, 0, 0, 0, 0, source, 0, Some(&visible));
            context.Flush();
        }
        Ok(Some(GpuFrame {
            device: self.device.clone(),
            texture,
            width,
            height,
            pts_us,
        }))
    }

    fn acquire(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<Option<Arc<ID3D11Texture2D>>, VideoError> {
        if self.size != (width, height) {
            self.textures.clear();
            self.size = (width, height);
        }
        for texture in &mut self.textures {
            // Succeeds only while the pool holds the one reference.
            if Arc::get_mut(texture).is_some() {
                return Ok(Some(Arc::clone(texture)));
            }
        }
        if self.textures.len() >= MAX_POOLED_TEXTURES {
            return Ok(None);
        }
        let texture = Arc::new(self.device.create_texture(
            DXGI_FORMAT_B8G8R8A8_UNORM,
            self.size,
            TextureKind::Render,
        )?);
        self.textures.push(Arc::clone(&texture));
        Ok(Some(texture))
    }
}

/// Scales and converts [`GpuFrame`]s to limited-range BT.709 NV12 on the GPU, as the swscale
/// path does on the CPU.
pub(crate) struct Nv12Converter {
    device: GpuDevice,
    processor: Option<Processor>,
}

/// A video processor and the input and output sizes it was built for.
struct Processor {
    sizes: [(u32, u32); 2],
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Nv12Converter {
    pub(crate) fn new(device: GpuDevice) -> Self {
        Self {
            device,
            processor: None,
        }
    }

    pub(crate) fn device(&self) -> &GpuDevice {
        &self.device
    }

    /// Converts `frame` into `hw_frame`, a surface of an encoder's frame pool (see
    /// [`GpuDevice::create_nv12_frames`]) with a visible size of `width` × `height`.
    pub(crate) fn convert_into_hw_frame(
        &mut self,
        frame: &GpuFrame,
        hw_frame: &AvFrame,
        width: u32,
        height: u32,
    ) -> Result<(), VideoError> {
        let raw_frame = hw_frame.as_ref();
        if raw_frame.format != raw::AVPixelFormat_AV_PIX_FMT_D3D11 {
            return Err(VideoError::InvalidFrameLayout("not a D3D11 frame"));
        }
        let texture = raw_frame.data[0].cast::<c_void>();
        // SAFETY: A D3D11 frame's `data[0]` is an `ID3D11Texture2D` it holds a reference to.
        let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&texture) }
            .ok_or(VideoError::Allocation("D3D11 encoder surface"))?;
        self.convert(frame, texture, (width, height))?;
        // SAFETY: `context` is valid and multithread-protected; flushing submits `VideoProcessorBlt`
        // before NVENC/AMF maps the D3D11 surface.
        unsafe { self.device.inner.context.Flush() };
        Ok(())
    }

    fn convert(
        &mut self,
        frame: &GpuFrame,
        target: &ID3D11Texture2D,
        target_size: (u32, u32),
    ) -> Result<(), VideoError> {
        if !self.device.is_same(&frame.device) {
            return Err(VideoError::InvalidFrameLayout(
                "frame belongs to another GPU device",
            ));
        }
        let Some((video_device, video_context)) = &self.device.inner.video else {
            return Err(VideoError::InvalidConfig("GPU has no video processor"));
        };
        let sizes = [(frame.width, frame.height), target_size];
        let current = self.processor.take().filter(|p| p.sizes == sizes);
        let Processor {
            enumerator,
            processor,
            ..
        } = self.processor.insert(match current {
            Some(current) => current,
            None => Processor::create(video_device, video_context, sizes)?,
        });

        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut input_view = None;
        let mut output_view = None;
        // SAFETY: Both textures belong to this device, and the descriptions and out-pointers are
        // valid for the calls.
        unsafe {
            video_device
                .CreateVideoProcessorInputView(
                    &*frame.texture,
                    &*enumerator,
                    &input_desc,
                    Some(&mut input_view),
                )
                .map_err(gpu_error("CreateVideoProcessorInputView"))?;
            video_device
                .CreateVideoProcessorOutputView(
                    target,
                    &*enumerator,
                    &output_desc,
                    Some(&mut output_view),
                )
                .map_err(gpu_error("CreateVideoProcessorOutputView"))?;
        }

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(input_view),
            ..Default::default()
        };
        // SAFETY: The processor, its views and `stream` are valid for the call.
        let result = unsafe {
            video_context.VideoProcessorBlt(
                &*processor,
                output_view.as_ref(),
                0,
                slice::from_ref(&stream),
            )
        };
        drop(ManuallyDrop::into_inner(stream.pInputSurface));
        result.map_err(gpu_error("VideoProcessorBlt"))
    }
}

impl Processor {
    fn create(
        video_device: &ID3D11VideoDevice,
        video_context: &ID3D11VideoContext1,
        sizes: [(u32, u32); 2],
    ) -> Result<Self, VideoError> {
        let [(in_w, in_h), (out_w, out_h)] = sizes;
        // Only a hint for frame rate conversion, which isn't used.
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: rate,
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `desc` and the rectangles outlive the calls that read them, and every
        // interface belongs to the same device.
        unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(gpu_error("CreateVideoProcessorEnumerator"))?;
            for (format, needed) in [
                (
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
                ),
                (
                    DXGI_FORMAT_NV12,
                    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
                ),
            ] {
                let support = enumerator
                    .CheckVideoProcessorFormat(format)
                    .map_err(gpu_error("CheckVideoProcessorFormat"))?;
                if support & needed.0 as u32 == 0 {
                    return Err(VideoError::InvalidConfig(
                        "GPU video processor can't convert BGRA to NV12",
                    ));
                }
            }
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(gpu_error("CreateVideoProcessor"))?;

            let rect = |width: u32, height: u32| RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            let (source, target) = (rect(in_w, in_h), rect(out_w, out_h));
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Leaves the picture alone: no denoising, sharpening or contrast "enhancement".
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&target));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            video_context.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            video_context.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            Ok(Self {
                sizes,
                enumerator,
                processor,
            })
        }
    }
}

/// Scales [`GpuFrame`]s to NV12 on the GPU and reads back only the (small) result, for the local
/// preview.
pub(crate) struct Nv12Downloader {
    converter: Nv12Converter,
    /// The conversion target and the staging texture it is read back through.
    textures: Option<[ID3D11Texture2D; 2]>,
}

impl Nv12Downloader {
    pub(crate) fn new(device: GpuDevice) -> Self {
        Self {
            converter: Nv12Converter::new(device),
            textures: None,
        }
    }

    /// Returns `frame` as a tightly packed `width` × `height` NV12 frame. Both must be even.
    pub(crate) fn download(
        &mut self,
        frame: &GpuFrame,
        width: u32,
        height: u32,
    ) -> Result<VideoFrame, VideoError> {
        let size = (width, height);
        let device = self.converter.device.clone();
        let current = self
            .textures
            .take()
            .filter(|[target, _]| texture_size(target) == size);
        let [target, staging] = self.textures.insert(match current {
            Some(current) => current,
            None => [
                device.create_texture(DXGI_FORMAT_NV12, size, TextureKind::Render)?,
                device.create_texture(DXGI_FORMAT_NV12, size, TextureKind::Staging)?,
            ],
        });
        self.converter.convert(frame, target, size)?;
        // SAFETY: Both textures belong to this device and have the same size and format.
        unsafe { device.inner.context.CopyResource(&*staging, &*target) };
        let (w, h) = (width as usize, height as usize);
        let planes = device.read_staging(staging, |mapped| {
            let mut y = Vec::with_capacity(w * h);
            let mut uv = Vec::with_capacity(w * h / 2);
            // SAFETY: A mapped NV12 texture holds `h` luma rows followed by `h / 2` rows of
            // interleaved chroma, all `RowPitch >= w` bytes apart.
            unsafe {
                append_rows(&mut y, mapped, 0, w, h);
                append_rows(&mut uv, mapped, h, w, h / 2);
            }
            vec![y, uv]
        })?;
        Ok(VideoFrame {
            width,
            height,
            format: PixelFormat::Nv12,
            pts_us: frame.pts_us,
            planes,
            strides: vec![w, w],
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The default GPU, or `None` (skipping the test) on machines without one, such as CI.
    pub(crate) fn test_device() -> Option<GpuDevice> {
        GpuDevice::create()
            .ok()
            .filter(|device| device.inner.video.is_some())
    }

    /// Uploads a tightly packed BGRA `frame` into a texture of its own.
    pub(crate) fn upload(device: &GpuDevice, frame: &VideoFrame) -> GpuFrame {
        assert_eq!(frame.format, PixelFormat::Bgra);
        let texture = device
            .create_texture(
                DXGI_FORMAT_B8G8R8A8_UNORM,
                (frame.width, frame.height),
                TextureKind::Render,
            )
            .expect("create texture");
        // SAFETY: `planes[0]` holds `height` rows of `strides[0]` bytes.
        unsafe {
            device.inner.context.UpdateSubresource(
                &texture,
                0,
                None,
                frame.planes[0].as_ptr().cast(),
                frame.strides[0] as u32,
                0,
            );
        }
        GpuFrame {
            device: device.clone(),
            texture: Arc::new(texture),
            width: frame.width,
            height: frame.height,
            pts_us: frame.pts_us,
        }
    }

    pub(crate) fn solid_bgra(width: u32, height: u32, bgra: [u8; 4]) -> VideoFrame {
        let mut frame = VideoFrame::new_bgra(width, height, 42);
        for pixel in frame.planes[0].as_chunks_mut::<4>().0 {
            *pixel = bgra;
        }
        frame
    }

    #[test]
    fn conversion_matches_the_limited_range_bt709_of_the_cpu_path() {
        let Some(device) = test_device() else { return };
        let mut downloader = Nv12Downloader::new(device.clone());
        // (BGRA colour, expected Y, Cb, Cr), as for `Nv12Scaler`. Captured windows can have
        // see-through pixels; the CPU path ignores alpha, so it must not darken them here.
        let cases = [
            ([255, 255, 255, 255], [235, 128, 128]),
            ([0, 0, 0, 255], [16, 128, 128]),
            ([0, 0, 255, 255], [63, 102, 240]),
            ([255, 0, 0, 255], [32, 240, 118]),
            ([255, 255, 255, 0], [235, 128, 128]),
            ([0, 0, 255, 128], [63, 102, 240]),
        ];
        for (bgra, want) in cases {
            for (width, height) in [(640, 360), (320, 180)] {
                let frame = upload(&device, &solid_bgra(640, 360, bgra));
                let out = downloader.download(&frame, width, height).expect("convert");
                assert_eq!((out.width, out.height, out.pts_us), (width, height, 42));
                out.validate().expect("valid NV12 output");
                let (w, h) = (width as usize, height as usize);
                let uv = w * (h / 4) + w / 2;
                let got = [
                    out.planes[0][w * (h / 2) + w / 2],
                    out.planes[1][uv],
                    out.planes[1][uv + 1],
                ];
                assert!(
                    got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 2),
                    "{bgra:?} at {width}x{height}: got {got:?}, want {want:?}"
                );
            }
        }
    }

    #[test]
    fn conversion_puts_every_pixel_where_the_cpu_path_does() {
        let Some(device) = test_device() else { return };
        // Blue grows to the right and green downwards, so a shifted, flipped or cropped picture
        // differs.
        let mut frame = VideoFrame::new_bgra(640, 360, 0);
        for (i, pixel) in frame.planes[0]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .enumerate()
        {
            *pixel = [
                (i % 640 * 255 / 639) as u8,
                (i / 640 * 255 / 359) as u8,
                40,
                255,
            ];
        }
        let uploaded = upload(&device, &frame);
        // Widths are multiples of 16: for others, the threads of `libswscale` overwrite a few
        // pixels of each other's rows, so its result is no reference.
        for (width, height) in [(640, 360), (432, 240), (320, 180)] {
            let gpu = Nv12Downloader::new(device.clone())
                .download(&uploaded, width, height)
                .expect("convert on the GPU");
            let cpu = crate::Nv12Scaler::new()
                .to_nv12(&frame, width, height)
                .expect("convert on the CPU");
            for (plane, (gpu, cpu)) in gpu.planes.iter().zip(&cpu.planes).enumerate() {
                assert_eq!(gpu.len(), cpu.len());
                let worst = gpu.iter().zip(cpu).map(|(g, c)| g.abs_diff(*c)).max();
                assert!(
                    worst <= Some(4),
                    "plane {plane} at {width}x{height} is off by up to {worst:?}"
                );
            }
        }
    }

    #[test]
    fn downloads_return_the_captured_pixels() {
        let Some(device) = test_device() else { return };
        // A width whose rows the GPU pads.
        let mut source = VideoFrame::new_bgra(318, 46, 7);
        for (i, byte) in source.planes[0].iter_mut().enumerate() {
            *byte = (i * 31 % 251) as u8;
        }
        let out = upload(&device, &source).download_bgra().expect("download");
        assert_eq!((out.width, out.height, out.pts_us), (318, 46, 7));
        assert_eq!(out.planes, source.planes);
    }

    #[test]
    fn pool_never_hands_out_a_texture_that_a_frame_still_holds() {
        let Some(device) = test_device() else { return };
        let mut pool = TexturePool::new(device.clone());
        let mut copy = |shade: u8, width| {
            let source = upload(&device, &solid_bgra(64, 32, [shade, shade, shade, 255]));
            pool.copy_frame(&source.texture, width, 32, 0)
                .expect("copy")
        };
        let shade = |frame: &GpuFrame| frame.download_bgra().unwrap().planes[0][0];

        let mut held: Vec<GpuFrame> = (0..MAX_POOLED_TEXTURES as u8)
            .map(|shade| copy(shade, 64).expect("a free texture"))
            .collect();
        assert!(copy(99, 64).is_none(), "every texture is in use");

        // A clone keeps the texture in use as well.
        let clone = held[2].clone();
        drop(held.remove(2));
        assert!(copy(99, 64).is_none());
        drop(clone);
        let reused = copy(99, 64).expect("the released texture");
        assert!(copy(98, 64).is_none());
        assert_eq!(shade(&reused), 99);
        let shades: Vec<u8> = held.iter().map(shade).collect();
        assert_eq!(
            shades,
            [0, 1, 3, 4, 5, 6, 7],
            "held frames keep their picture"
        );

        // A new size starts over, and frames of the old size stay valid.
        let cropped = copy(50, 32).expect("a texture of the new size");
        assert_eq!((cropped.width(), shade(&cropped)), (32, 50));
        assert_eq!(shade(&held[0]), 0);
    }
}
