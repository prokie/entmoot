//! Chooses the library that encodes or decodes a stream.
//!
//! That is FFmpeg, unless the feature `ffmpeg-rs` is enabled. Then the library
//! [`ffmpeg_rs`](crate::native) is tried first, and FFmpeg does what it can't: codecs that the GPU
//! doesn't support, 4:4:4, and streams that turn out not to be playable.
//! `ENTMOOT_VIDEO_BACKEND=ffmpeg` or `ENTMOOT_VIDEO_BACKEND=ffmpeg-rs` uses only that library, to
//! compare the two or to work around a driver.

use entmoot_proto::media::VideoCodecId;

use crate::gpu::GpuDevice;
use crate::{VideoDecoder, VideoEncoder, VideoEncoderConfig, VideoError};

/// Opens the best available encoder for `cfg`: on the GPU if `cfg.prefer_hardware` is set and it
/// can, else on the CPU.
///
/// `device` is where the frames are captured, see
/// [`VideoCaptureStream::gpu_device`](crate::VideoCaptureStream::gpu_device). If the encoder can
/// read them there, [`VideoEncoder::encode_captured`] leaves them in GPU memory.
///
/// # Errors
/// [`VideoError::InvalidDimensions`] or [`VideoError::InvalidConfig`] if `cfg` is invalid, or the
/// last encoder's error if none can be opened.
pub fn open_encoder(
    cfg: VideoEncoderConfig,
    device: Option<GpuDevice>,
) -> Result<Box<dyn VideoEncoder>, VideoError> {
    #[cfg(feature = "ffmpeg-rs")]
    {
        choice::open_encoder(cfg, device)
    }
    #[cfg(not(feature = "ffmpeg-rs"))]
    {
        let encoder = crate::FfmpegVideoEncoder::open_with_device(cfg, device)?;
        Ok(Box::new(encoder))
    }
}

/// Opens the best available decoder for `codec`: on the GPU if `prefer_hardware` is set and it can,
/// else on the CPU.
///
/// # Errors
/// The last decoder's error if none can be opened.
pub fn open_decoder(
    codec: VideoCodecId,
    prefer_hardware: bool,
) -> Result<Box<dyn VideoDecoder>, VideoError> {
    #[cfg(feature = "ffmpeg-rs")]
    {
        choice::open_decoder(codec, prefer_hardware)
    }
    #[cfg(not(feature = "ffmpeg-rs"))]
    {
        let decoder = crate::FfmpegVideoDecoder::open(codec, prefer_hardware)?;
        Ok(Box::new(decoder))
    }
}

/// Whether `ffmpeg_rs` may be used at all.
#[cfg(feature = "ffmpeg-rs")]
pub(crate) fn native_enabled() -> bool {
    choice::selected_library() != Some(choice::Library::Ffmpeg)
}

#[cfg(feature = "ffmpeg-rs")]
mod choice {
    use std::sync::{Mutex, PoisonError};

    use tracing::{debug, info, warn};

    use super::*;
    use crate::native::{self, NativeVideoDecoder, NativeVideoEncoder};
    use crate::probe::DecoderBackendKind;
    use crate::{FfmpegVideoDecoder, FfmpegVideoEncoder, VideoFrame};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Library {
        Ffmpeg,
        FfmpegRs,
    }

    /// The library that `ENTMOOT_VIDEO_BACKEND` limits the choice to, if any.
    pub(super) fn selected_library() -> Option<Library> {
        let value = std::env::var_os("ENTMOOT_VIDEO_BACKEND")?;
        match value.to_str() {
            Some("ffmpeg") => Some(Library::Ffmpeg),
            Some("ffmpeg-rs") => Some(Library::FfmpegRs),
            _ => {
                warn!(?value, "ignored unknown ENTMOOT_VIDEO_BACKEND");
                None
            }
        }
    }

    /// One way to encode or decode.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Choice {
        library: Library,
        hardware: bool,
    }

    /// The ways to try, best first: any hardware is better than software.
    fn choices(prefer_hardware: bool, selected: Option<Library>) -> Vec<Choice> {
        [
            (Library::FfmpegRs, true),
            (Library::Ffmpeg, true),
            (Library::FfmpegRs, false),
            (Library::Ffmpeg, false),
        ]
        .into_iter()
        .map(|(library, hardware)| Choice { library, hardware })
        .filter(|choice| prefer_hardware || !choice.hardware)
        .filter(|choice| selected.is_none_or(|library| library == choice.library))
        .collect()
    }

    impl Choice {
        fn open_encoder(
            self,
            cfg: VideoEncoderConfig,
            device: Option<GpuDevice>,
        ) -> Result<Box<dyn VideoEncoder>, VideoError> {
            Ok(match (self.library, self.hardware) {
                (Library::FfmpegRs, true) => {
                    Box::new(NativeVideoEncoder::open_hardware(cfg, device)?)
                }
                #[cfg(feature = "ffmpeg-rs-software")]
                (Library::FfmpegRs, false) => Box::new(NativeVideoEncoder::open_software(cfg)?),
                #[cfg(not(feature = "ffmpeg-rs-software"))]
                (Library::FfmpegRs, false) => {
                    return Err(VideoError::NoEncoderAvailable(cfg.codec));
                }
                (Library::Ffmpeg, hardware) => {
                    Box::new(FfmpegVideoEncoder::open_kind(cfg, device, hardware)?)
                }
            })
        }

        fn open_decoder(self, codec: VideoCodecId) -> Result<Box<dyn VideoDecoder>, VideoError> {
            Ok(match (self.library, self.hardware) {
                (Library::FfmpegRs, true) => Box::new(NativeVideoDecoder::open_hardware(codec)?),
                #[cfg(feature = "ffmpeg-rs-software")]
                (Library::FfmpegRs, false) => Box::new(NativeVideoDecoder::open_software(codec)?),
                #[cfg(not(feature = "ffmpeg-rs-software"))]
                (Library::FfmpegRs, false) => return Err(VideoError::NoDecoderAvailable(codec)),
                (Library::Ffmpeg, hardware) => {
                    Box::new(FfmpegVideoDecoder::open_kind(codec, hardware)?)
                }
            })
        }
    }

    pub(super) fn open_encoder(
        cfg: VideoEncoderConfig,
        device: Option<GpuDevice>,
    ) -> Result<Box<dyn VideoEncoder>, VideoError> {
        cfg.validate()?;
        let prefer_hardware = cfg.prefer_hardware && crate::hardware_enabled();
        let mut last_error = None;
        for choice in choices(prefer_hardware, selected_library()) {
            match choice.open_encoder(cfg, device.clone()) {
                Ok(encoder) => {
                    info!(
                        backend = %encoder.backend_label(),
                        width = cfg.width,
                        height = cfg.height,
                        fps = cfg.fps_num,
                        bitrate_kbps = cfg.bitrate_kbps,
                        chroma_444 = cfg.chroma_444,
                        "opened video encoder"
                    );
                    return Ok(encoder);
                }
                Err(e) => {
                    debug!(codec = ?cfg.codec, ?choice, error = %e, "no video encoder; trying fallback");
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or(VideoError::NoEncoderAvailable(cfg.codec)))
    }

    pub(super) fn open_decoder(
        codec: VideoCodecId,
        prefer_hardware: bool,
    ) -> Result<Box<dyn VideoDecoder>, VideoError> {
        let prefer_hardware = prefer_hardware && crate::hardware_enabled();
        let choices = choices(prefer_hardware, selected_library());
        Ok(Box::new(FallbackDecoder::open(codec, choices)?))
    }

    /// Hardware decoders that are open in this process.
    #[derive(Default)]
    struct OpenDecoders {
        av1: usize,
        others: usize,
    }

    impl OpenDecoders {
        const fn new() -> Self {
            Self { av1: 0, others: 0 }
        }

        /// The number of decoders for `codec`, and of those that it may disturb.
        fn counts(&mut self, codec: VideoCodecId) -> (&mut usize, usize) {
            match codec {
                VideoCodecId::Av1 => (&mut self.av1, self.others),
                VideoCodecId::Hevc | VideoCodecId::H264 => (&mut self.others, self.av1),
            }
        }
    }

    static OPEN_DECODERS: Mutex<OpenDecoders> = Mutex::new(OpenDecoders::new());

    /// Permission to have a hardware decoder for a codec open, until this is dropped.
    struct HardwareSlot(VideoCodecId);

    impl HardwareSlot {
        /// Returns `None` if decoders that are open already rule out one for `codec`. See
        /// [`native::av1_disturbs_other_decoders`].
        fn acquire(codec: VideoCodecId, av1_disturbs_others: bool) -> Option<Self> {
            let mut open = OPEN_DECODERS.lock().unwrap_or_else(PoisonError::into_inner);
            let (count, disturbed) = open.counts(codec);
            if av1_disturbs_others && disturbed > 0 {
                return None;
            }
            *count += 1;
            Some(Self(codec))
        }
    }

    impl Drop for HardwareSlot {
        fn drop(&mut self) {
            let mut open = OPEN_DECODERS.lock().unwrap_or_else(PoisonError::into_inner);
            *open.counts(self.0).0 -= 1;
        }
    }

    /// A decoder that is replaced by the next best one if it can't play its stream, which only
    /// turns out once the stream has started.
    struct FallbackDecoder {
        codec: VideoCodecId,
        // Dropped before `slot`, so another codec's decoder isn't opened too early.
        current: Box<dyn VideoDecoder>,
        slot: Option<HardwareSlot>,
        remaining: std::vec::IntoIter<Choice>,
        display_size: (u32, u32),
    }

    impl FallbackDecoder {
        fn open(codec: VideoCodecId, choices: Vec<Choice>) -> Result<Self, VideoError> {
            let mut remaining = choices.into_iter();
            let (current, slot) = open_next(codec, &mut remaining)?;
            Ok(Self {
                codec,
                current,
                slot,
                remaining,
                display_size: (0, 0),
            })
        }

        /// Replaces the decoder if `error` means that it can't play the stream.
        fn handle(&mut self, error: &VideoError) {
            let is_final = matches!(
                error,
                VideoError::Native(
                    ffmpeg_rs::Error::Unsupported(_)
                        | ffmpeg_rs::Error::InvalidDimensions { .. }
                        | ffmpeg_rs::Error::NotAvailable(_)
                        | ffmpeg_rs::Error::Driver { .. }
                )
            );
            if !is_final {
                return;
            }
            let failed = self.current.backend_label();
            match open_next(self.codec, &mut self.remaining) {
                Ok((mut decoder, slot)) => {
                    let (width, height) = self.display_size;
                    decoder.set_display_dimensions(width, height);
                    self.current = decoder;
                    self.slot = slot;
                    warn!(
                        error = %error,
                        failed,
                        backend = %self.current.backend_label(),
                        "video decoder can't play this stream; another one continues at the next keyframe"
                    );
                }
                Err(_) => {
                    debug!(error = %error, failed, "no other video decoder for this stream");
                }
            }
        }
    }

    /// Opens the first of the `remaining` choices that works.
    fn open_next(
        codec: VideoCodecId,
        remaining: &mut std::vec::IntoIter<Choice>,
    ) -> Result<(Box<dyn VideoDecoder>, Option<HardwareSlot>), VideoError> {
        let mut last_error = None;
        for choice in remaining {
            let mut slot = None;
            if choice.hardware {
                slot = HardwareSlot::acquire(codec, native::av1_disturbs_other_decoders());
                if slot.is_none() {
                    info!(
                        ?codec,
                        "decoding in software: this GPU's driver loses pictures while it decodes AV1 and another codec"
                    );
                    continue;
                }
            }
            match choice.open_decoder(codec) {
                Ok(decoder) => {
                    info!(backend = %decoder.backend_label(), "opened video decoder");
                    return Ok((decoder, slot));
                }
                Err(e) => {
                    debug!(?codec, ?choice, error = %e, "no video decoder; trying fallback");
                    last_error = Some(e);
                }
            }
        }
        Err(last_error.unwrap_or(VideoError::NoDecoderAvailable(codec)))
    }

    impl VideoDecoder for FallbackDecoder {
        fn codec(&self) -> VideoCodecId {
            self.codec
        }

        fn name(&self) -> &str {
            self.current.name()
        }

        fn backend_kind(&self) -> DecoderBackendKind {
            self.current.backend_kind()
        }

        fn backend_label(&self) -> String {
            self.current.backend_label()
        }

        fn decode(
            &mut self,
            packet: &[u8],
            pts_us: u64,
            out: &mut Vec<VideoFrame>,
        ) -> Result<(), VideoError> {
            // The packet isn't given to the next decoder, because it may not be a keyframe.
            self.current
                .decode(packet, pts_us, out)
                .inspect_err(|e| self.handle(e))
        }

        fn flush(&mut self, out: &mut Vec<VideoFrame>) -> Result<(), VideoError> {
            self.current.flush(out)
        }

        fn reset(&mut self) {
            self.current.reset();
        }

        fn set_display_dimensions(&mut self, width: u32, height: u32) {
            self.display_size = (width, height);
            self.current.set_display_dimensions(width, height);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::VideoError;

        #[test]
        fn hardware_is_tried_before_software_and_ffmpeg_rs_before_ffmpeg() {
            let names = |prefer_hardware, selected| -> Vec<_> {
                choices(prefer_hardware, selected)
                    .iter()
                    .map(|c| (c.library, c.hardware))
                    .collect()
            };
            use Library::{Ffmpeg, FfmpegRs};
            assert_eq!(
                names(true, None),
                [
                    (FfmpegRs, true),
                    (Ffmpeg, true),
                    (FfmpegRs, false),
                    (Ffmpeg, false)
                ]
            );
            assert_eq!(names(false, None), [(FfmpegRs, false), (Ffmpeg, false)]);
            assert_eq!(names(true, Some(Ffmpeg)), [(Ffmpeg, true), (Ffmpeg, false)]);
            assert_eq!(names(false, Some(FfmpegRs)), [(FfmpegRs, false)]);
        }

        #[test]
        fn av1_and_other_codecs_are_not_decoded_by_affected_hardware_together() {
            use VideoCodecId::{Av1, H264, Hevc};
            let _hw_guard = crate::tests::HW_VIDEO_TEST_LOCK
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let acquire = |codec| HardwareSlot::acquire(codec, true);

            let av1 = acquire(Av1).expect("nothing else is open");
            let second = acquire(Av1).expect("the same codec is no problem");
            assert!(acquire(H264).is_none() && acquire(Hevc).is_none());
            // Other GPUs have no such limit.
            assert!(HardwareSlot::acquire(H264, false).is_some());
            drop(av1);
            assert!(acquire(H264).is_none(), "one AV1 decoder is left");
            drop(second);

            let h264 = acquire(H264).expect("no AV1 decoder is left");
            let hevc = acquire(Hevc).expect("these two get along");
            assert!(acquire(Av1).is_none());
            drop((h264, hevc));
            assert!(acquire(Av1).is_some());
        }

        /// Encodes a 4:4:4 stream, which `ffmpeg_rs` doesn't support, and plays it with a decoder
        /// that starts with that library.
        #[test]
        fn streams_that_ffmpeg_rs_cannot_play_continue_with_ffmpeg() {
            let _hw_guard = crate::tests::HW_VIDEO_TEST_LOCK
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let cfg = VideoEncoderConfig {
                width: 320,
                height: 180,
                chroma_444: true,
                prefer_hardware: false,
                ..VideoEncoderConfig::preset_1080p60(VideoCodecId::H264)
            };
            let Ok(mut encoder) = FfmpegVideoEncoder::open(cfg) else {
                return;
            };
            let choices = choices(true, None);
            let mut decoder = FallbackDecoder::open(VideoCodecId::H264, choices).expect("decoder");
            if decoder.name() != "ffmpeg_rs" {
                // This machine has no GPU.
                return;
            }
            decoder.set_display_dimensions(320, 180);

            let mut decoded = Vec::new();
            let mut errors = 0;
            for index in 0..6 {
                // As the viewer does after an error.
                encoder.request_keyframe();
                let mut packets = Vec::new();
                encoder
                    .encode(&VideoFrame::new_bgra(320, 180, index), &mut packets)
                    .expect("encode");
                for packet in packets {
                    match decoder.decode(&packet.data, packet.pts_us, &mut decoded) {
                        Ok(()) => {}
                        Err(VideoError::Native(_)) => errors += 1,
                        Err(e) => panic!("{}: {e}", decoder.backend_label()),
                    }
                }
            }
            assert!((1..=2).contains(&errors), "{errors} errors");
            assert_ne!(decoder.name(), "ffmpeg_rs");
            assert_eq!(decoded.len(), 6 - errors);
            assert_eq!((decoded[0].width, decoded[0].height), (320, 180));
        }
    }
}
