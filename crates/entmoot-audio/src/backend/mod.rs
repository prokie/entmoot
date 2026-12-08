//! OS-native audio I/O backend implementations (Linux PipeWire, Windows WASAPI).

#[cfg(target_os = "linux")]
pub mod pipewire;

#[cfg(target_os = "windows")]
pub mod wasapi;

use crate::io::{
    AudioAppSource, AudioBackend, AudioDeviceInfo, AudioDeviceKind, AudioIoError, CaptureStream,
    PlaybackStream, StreamConfig,
};

/// Default OS-native audio backend for the current platform.
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeAudioBackend;

impl AudioBackend for NativeAudioBackend {
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioIoError> {
        #[cfg(target_os = "linux")]
        {
            pipewire::list_devices()
        }
        #[cfg(target_os = "windows")]
        {
            wasapi::list_devices()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            Err(AudioIoError::UnsupportedPlatform)
        }
    }
    fn list_app_audio_sources(&self) -> Result<Vec<AudioAppSource>, AudioIoError> {
        #[cfg(target_os = "linux")]
        {
            pipewire::list_app_audio_sources()
        }
        #[cfg(target_os = "windows")]
        {
            wasapi::list_app_audio_sources()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            Err(AudioIoError::UnsupportedPlatform)
        }
    }

    fn open_capture(&self, cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
        cfg.validate()?;
        #[cfg(target_os = "linux")]
        {
            pipewire::open_capture(cfg)
        }
        #[cfg(target_os = "windows")]
        {
            wasapi::open_capture(cfg)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = cfg;
            Err(AudioIoError::UnsupportedPlatform)
        }
    }

    fn open_app_audio_capture(
        &self,
        source_id: &str,
        cfg: StreamConfig,
    ) -> Result<CaptureStream, AudioIoError> {
        cfg.validate()?;
        #[cfg(target_os = "linux")]
        {
            pipewire::open_app_audio_capture(source_id, cfg)
        }
        #[cfg(target_os = "windows")]
        {
            wasapi::open_app_audio_capture(source_id, cfg)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = (source_id, cfg);
            Err(AudioIoError::UnsupportedPlatform)
        }
    }

    fn open_playback(&self, cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
        cfg.validate()?;
        #[cfg(target_os = "linux")]
        {
            pipewire::open_playback(cfg)
        }
        #[cfg(target_os = "windows")]
        {
            wasapi::open_playback(cfg)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let _ = cfg;
            Err(AudioIoError::UnsupportedPlatform)
        }
    }

    fn default_device_id(&self, kind: AudioDeviceKind) -> Option<String> {
        // PipeWire's session manager moves streams without a target to the new default itself.
        #[cfg(target_os = "windows")]
        {
            wasapi::default_device_id(kind)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = kind;
            None
        }
    }
}

/// Returns the default OS-native [`AudioBackend`] for the current platform.
pub const fn default_backend() -> NativeAudioBackend {
    NativeAudioBackend
}
