//! Thin, RAII-safe wrappers over allowlisted FFmpeg `libavcodec` / `libavutil` / `libswscale` FFI.

use std::ffi::{CStr, CString, c_char, c_int};
use std::ptr::{self, NonNull};
use std::sync::Once;

use entmoot_proto::media::VideoCodecId;

use crate::{PixelFormat, VideoError};

#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
pub(crate) mod raw {
    include!(concat!(env!("OUT_DIR"), "/ffmpeg_bindings.rs"));
}

pub(crate) const AVERROR_EAGAIN: c_int = -(raw::EAGAIN as c_int);
pub(crate) const AVERROR_EOF: c_int =
    -((b'E' as c_int) | ((b'O' as c_int) << 8) | ((b'F' as c_int) << 16) | ((b' ' as c_int) << 24));

static LOG_INIT: Once = Once::new();

pub(crate) fn init_ffmpeg_logging() {
    LOG_INIT.call_once(|| {
        // Silence raw C stderr spam (e.g. probing `nvenc` on AMD/Intel GPUs); our Rust wrappers
        // surface all FFmpeg failures cleanly through `tracing` and `VideoError`.
        // SAFETY: `av_log_set_level` is safe to invoke once before codec operations.
        unsafe {
            raw::av_log_set_level(raw::AV_LOG_QUIET as c_int);
        }
    });
}

pub(crate) fn av_err_string(code: c_int) -> String {
    let mut buf = [0 as c_char; 128];
    // SAFETY: `buf` is valid writable storage of length 128.
    let rc = unsafe { raw::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    if rc == 0 {
        // SAFETY: `av_strerror` null-terminates the buffer on success.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        format!("FFmpeg error code {code}")
    }
}

pub(crate) fn check_av(code: c_int, context: &'static str) -> Result<c_int, VideoError> {
    if code >= 0 {
        Ok(code)
    } else {
        Err(VideoError::Ffmpeg {
            context,
            code,
            message: av_err_string(code),
        })
    }
}

pub(crate) const fn codec_id_to_av(codec: VideoCodecId) -> raw::AVCodecID {
    match codec {
        VideoCodecId::H264 => raw::AVCodecID_AV_CODEC_ID_H264,
        VideoCodecId::Hevc => raw::AVCodecID_AV_CODEC_ID_HEVC,
        VideoCodecId::Av1 => raw::AVCodecID_AV_CODEC_ID_AV1,
    }
}

pub(crate) const fn pixel_format_to_av(fmt: PixelFormat) -> raw::AVPixelFormat {
    match fmt {
        PixelFormat::Nv12 => raw::AVPixelFormat_AV_PIX_FMT_NV12,
        PixelFormat::Bgra => raw::AVPixelFormat_AV_PIX_FMT_BGRA,
        PixelFormat::Rgba => raw::AVPixelFormat_AV_PIX_FMT_RGBA,
        PixelFormat::Yuyv => raw::AVPixelFormat_AV_PIX_FMT_YUYV422,
        PixelFormat::Yuv420p => raw::AVPixelFormat_AV_PIX_FMT_YUV420P,
        PixelFormat::Yuv444p => raw::AVPixelFormat_AV_PIX_FMT_YUV444P,
    }
}

pub(crate) const fn is_hw_pix_fmt(fmt: raw::AVPixelFormat) -> bool {
    matches!(
        fmt,
        raw::AVPixelFormat_AV_PIX_FMT_VAAPI
            | raw::AVPixelFormat_AV_PIX_FMT_CUDA
            | raw::AVPixelFormat_AV_PIX_FMT_D3D11
            | raw::AVPixelFormat_AV_PIX_FMT_D3D11VA_VLD
            | raw::AVPixelFormat_AV_PIX_FMT_QSV
            | raw::AVPixelFormat_AV_PIX_FMT_VULKAN
    )
}

/// Owned RAII wrapper around `AVCodecContext`.
pub(crate) struct AvCodecContext {
    ptr: NonNull<raw::AVCodecContext>,
}

// SAFETY: `AVCodecContext` has no thread-local affinity and is exclusively owned (`&mut self`).
unsafe impl Send for AvCodecContext {}

impl AvCodecContext {
    pub(crate) fn alloc(codec: *const raw::AVCodec) -> Result<Self, VideoError> {
        // SAFETY: `codec` is a valid static `AVCodec` pointer returned by `avcodec_find_*`.
        let ptr = unsafe { raw::avcodec_alloc_context3(codec) };
        NonNull::new(ptr)
            .map(|ptr| Self { ptr })
            .ok_or(VideoError::Allocation("AVCodecContext"))
    }

    pub(crate) fn as_ptr(&self) -> *mut raw::AVCodecContext {
        self.ptr.as_ptr()
    }

    pub(crate) fn as_mut(&mut self) -> &mut raw::AVCodecContext {
        // SAFETY: `self` has exclusive ownership of `self.ptr`.
        unsafe { self.ptr.as_mut() }
    }

    pub(crate) fn set_priv_opt(&mut self, key: &str, value: &str) {
        let Ok(c_key) = CString::new(key) else {
            return;
        };
        let Ok(c_val) = CString::new(value) else {
            return;
        };
        // SAFETY: `priv_data` is valid on an allocated codec context; unrecognized options return
        // `AVERROR_OPTION_NOT_FOUND` harmlessly.
        unsafe {
            let priv_data = (*self.ptr.as_ptr()).priv_data;
            if !priv_data.is_null() {
                raw::av_opt_set(priv_data, c_key.as_ptr(), c_val.as_ptr(), 0);
            }
        }
    }
}

impl Drop for AvCodecContext {
    fn drop(&mut self) {
        let mut ptr = self.ptr.as_ptr();
        // SAFETY: `ptr` was allocated by `avcodec_alloc_context3` and is freed once here.
        unsafe {
            raw::avcodec_free_context(&mut ptr);
        }
    }
}

/// Owned RAII wrapper around `AVFrame`.
pub(crate) struct AvFrame {
    ptr: NonNull<raw::AVFrame>,
}

// SAFETY: `AVFrame` is exclusively owned (`&mut self`).
unsafe impl Send for AvFrame {}

impl AvFrame {
    pub(crate) fn alloc() -> Result<Self, VideoError> {
        // SAFETY: Allocates an empty `AVFrame`.
        let ptr = unsafe { raw::av_frame_alloc() };
        NonNull::new(ptr)
            .map(|ptr| Self { ptr })
            .ok_or(VideoError::Allocation("AVFrame"))
    }

    pub(crate) fn as_ptr(&self) -> *mut raw::AVFrame {
        self.ptr.as_ptr()
    }

    pub(crate) fn as_ref(&self) -> &raw::AVFrame {
        // SAFETY: `self.ptr` is non-null and valid for the lifetime of `self`.
        unsafe { self.ptr.as_ref() }
    }

    pub(crate) fn as_mut(&mut self) -> &mut raw::AVFrame {
        // SAFETY: `self` has exclusive ownership of `self.ptr`.
        unsafe { self.ptr.as_mut() }
    }

    pub(crate) fn unref(&mut self) {
        // SAFETY: Safe on any allocated `AVFrame`.
        unsafe { raw::av_frame_unref(self.ptr.as_ptr()) };
    }

    pub(crate) fn alloc_buffer(&mut self, align: c_int) -> Result<(), VideoError> {
        // SAFETY: Caller has populated `width`, `height`, and `format`.
        let rc = unsafe { raw::av_frame_get_buffer(self.ptr.as_ptr(), align) };
        check_av(rc, "av_frame_get_buffer")?;
        Ok(())
    }

    pub(crate) fn make_writable(&mut self) -> Result<(), VideoError> {
        // SAFETY: Safe on an allocated `AVFrame` with buffers.
        let rc = unsafe { raw::av_frame_make_writable(self.ptr.as_ptr()) };
        check_av(rc, "av_frame_make_writable")?;
        Ok(())
    }
}

impl Drop for AvFrame {
    fn drop(&mut self) {
        let mut ptr = self.ptr.as_ptr();
        // SAFETY: `ptr` was allocated by `av_frame_alloc` and is freed once here.
        unsafe { raw::av_frame_free(&mut ptr) };
    }
}

/// Owned RAII wrapper around `AVPacket`.
pub(crate) struct AvPacket {
    ptr: NonNull<raw::AVPacket>,
}

// SAFETY: `AVPacket` is exclusively owned (`&mut self`).
unsafe impl Send for AvPacket {}

impl AvPacket {
    pub(crate) fn alloc() -> Result<Self, VideoError> {
        // SAFETY: Allocates an empty `AVPacket`.
        let ptr = unsafe { raw::av_packet_alloc() };
        NonNull::new(ptr)
            .map(|ptr| Self { ptr })
            .ok_or(VideoError::Allocation("AVPacket"))
    }

    pub(crate) fn as_ptr(&self) -> *mut raw::AVPacket {
        self.ptr.as_ptr()
    }

    pub(crate) fn as_ref(&self) -> &raw::AVPacket {
        // SAFETY: `self.ptr` is non-null and valid for the lifetime of `self`.
        unsafe { self.ptr.as_ref() }
    }

    pub(crate) fn unref(&mut self) {
        // SAFETY: Safe on any allocated `AVPacket`.
        unsafe { raw::av_packet_unref(self.ptr.as_ptr()) };
    }
}

impl Drop for AvPacket {
    fn drop(&mut self) {
        let mut ptr = self.ptr.as_ptr();
        // SAFETY: `ptr` was allocated by `av_packet_alloc` and is freed once here.
        unsafe { raw::av_packet_free(&mut ptr) };
    }
}

/// Owned RAII wrapper around a reference-counted `AVBufferRef` (used for HW device & frame pools).
pub(crate) struct AvBufferRef {
    ptr: NonNull<raw::AVBufferRef>,
}

// SAFETY: `AVBufferRef` uses atomic refcounting inside `libavutil`.
unsafe impl Send for AvBufferRef {}

impl AvBufferRef {
    pub(crate) fn create_hw_device(
        device_type: raw::AVHWDeviceType,
        device_path: Option<&str>,
    ) -> Result<Self, VideoError> {
        let c_dev = device_path.and_then(|s| CString::new(s).ok());
        let dev_ptr = c_dev.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        let mut raw_buf: *mut raw::AVBufferRef = ptr::null_mut();
        // SAFETY: Creates a new reference-counted hardware device context if supported by the host.
        let rc = unsafe {
            raw::av_hwdevice_ctx_create(&mut raw_buf, device_type, dev_ptr, ptr::null_mut(), 0)
        };
        check_av(rc, "av_hwdevice_ctx_create")?;
        NonNull::new(raw_buf)
            .map(|ptr| Self { ptr })
            .ok_or(VideoError::Allocation("AVHWDeviceContext"))
    }

    pub(crate) fn from_raw(ptr: *mut raw::AVBufferRef) -> Result<Self, VideoError> {
        NonNull::new(ptr)
            .map(|ptr| Self { ptr })
            .ok_or(VideoError::Allocation("AVBufferRef"))
    }

    pub(crate) fn as_ptr(&self) -> *mut raw::AVBufferRef {
        self.ptr.as_ptr()
    }

    /// Creates a new owned `AVBufferRef` reference to hand into an `AVCodecContext`.
    pub(crate) fn clone_raw_ref(&self) -> Result<*mut raw::AVBufferRef, VideoError> {
        // SAFETY: `self.ptr` is a valid `AVBufferRef`.
        let cloned = unsafe { raw::av_buffer_ref(self.ptr.as_ptr()) };
        if cloned.is_null() {
            Err(VideoError::Allocation("av_buffer_ref"))
        } else {
            Ok(cloned)
        }
    }
}

impl Drop for AvBufferRef {
    fn drop(&mut self) {
        let mut ptr = self.ptr.as_ptr();
        // SAFETY: Releases one reference count from `AVBufferRef`.
        unsafe { raw::av_buffer_unref(&mut ptr) };
    }
}

/// Owned RAII wrapper around `AVDictionary`.
pub(crate) struct AvDictionary {
    ptr: *mut raw::AVDictionary,
}

impl AvDictionary {
    pub(crate) fn new() -> Self {
        Self {
            ptr: ptr::null_mut(),
        }
    }

    pub(crate) fn set(&mut self, key: &str, value: &str) {
        let Ok(c_key) = CString::new(key) else {
            return;
        };
        let Ok(c_val) = CString::new(value) else {
            return;
        };
        // SAFETY: Appends key/value pair into dictionary.
        unsafe {
            raw::av_dict_set(&mut self.ptr, c_key.as_ptr(), c_val.as_ptr(), 0);
        }
    }

    pub(crate) fn as_mut_ptr(&mut self) -> *mut *mut raw::AVDictionary {
        &mut self.ptr
    }

    /// Returns any option keys left unconsumed in the dictionary after `avcodec_open2`.
    pub(crate) fn leftover_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut entry: *const raw::AVDictionaryEntry = ptr::null();
        loop {
            // SAFETY: `self.ptr` is null or a valid `AVDictionary`; `entry` is null or the
            // previous pointer returned by `av_dict_iterate`.
            entry = unsafe { raw::av_dict_iterate(self.ptr, entry) };
            if entry.is_null() {
                break;
            }
            // SAFETY: `entry.key` is a valid null-terminated C string owned by the dictionary.
            let key = unsafe { CStr::from_ptr((*entry).key) }
                .to_string_lossy()
                .into_owned();
            out.push(key);
        }
        out
    }
}

impl Drop for AvDictionary {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Frees remaining dictionary entries.
            unsafe { raw::av_dict_free(&mut self.ptr) };
        }
    }
}
