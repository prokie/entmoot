//! Stand-ins for the types in `d3d11.rs` on platforms without a zero-copy capture path. They
//! can't be constructed, so shared code handles GPU frames without platform checks.

use std::convert::Infallible;

use crate::ffi::{AvBufferRef, AvFrame};
use crate::{VideoError, VideoFrame};

/// A GPU shared by a capture session, its encoder and its preview. Only Windows has one so far.
#[derive(Debug, Clone)]
pub struct GpuDevice(Infallible);

impl GpuDevice {
    pub(crate) fn has_video_processor(&self) -> bool {
        match self.0 {}
    }

    pub(crate) fn create_nv12_frames(
        &self,
        _width: u32,
        _height: u32,
    ) -> Result<AvBufferRef, VideoError> {
        match self.0 {}
    }
}

/// A captured frame in GPU memory. Only Windows screen capture produces these so far.
#[derive(Debug, Clone)]
pub struct GpuFrame(Infallible);

impl GpuFrame {
    /// Frame width in pixels.
    pub fn width(&self) -> u32 {
        match self.0 {}
    }

    /// Frame height in pixels.
    pub fn height(&self) -> u32 {
        match self.0 {}
    }

    /// Presentation timestamp in microseconds.
    pub fn pts_us(&self) -> u64 {
        match self.0 {}
    }

    pub(crate) fn set_pts_us(&mut self, _pts_us: u64) {
        match self.0 {}
    }

    pub(crate) fn device(&self) -> &GpuDevice {
        match self.0 {}
    }

    /// Copies the frame into CPU memory, for encoders that can't read GPU textures.
    ///
    /// # Errors
    /// If the GPU refuses or doesn't finish the copy.
    pub fn download_bgra(&self) -> Result<VideoFrame, VideoError> {
        match self.0 {}
    }
}

/// Converts [`GpuFrame`]s to NV12 on the GPU.
pub(crate) struct Nv12Converter(GpuDevice);

impl Nv12Converter {
    pub(crate) fn new(device: GpuDevice) -> Self {
        Self(device)
    }

    pub(crate) fn device(&self) -> &GpuDevice {
        &self.0
    }

    pub(crate) fn convert_into_hw_frame(
        &mut self,
        _frame: &GpuFrame,
        _hw_frame: &AvFrame,
        _width: u32,
        _height: u32,
    ) -> Result<(), VideoError> {
        match self.0.0 {}
    }
}

/// Converts [`GpuFrame`]s to small NV12 frames in CPU memory.
pub(crate) struct Nv12Downloader(GpuDevice);

impl Nv12Downloader {
    pub(crate) fn new(device: GpuDevice) -> Self {
        Self(device)
    }

    pub(crate) fn download(
        &mut self,
        _frame: &GpuFrame,
        _width: u32,
        _height: u32,
    ) -> Result<VideoFrame, VideoError> {
        match self.0.0 {}
    }
}
