use std::ops::{BitOr, BitOrAssign};

use bytes::{Buf, BufMut};
use thiserror::Error;

#[cfg(feature = "wire")]
use crate::wire;

pub const MEDIA_HEADER_VERSION: u8 = 2;
pub const MAX_VIDEO_FRAME_BYTES: u32 = 16 * 1024 * 1024; // 16 MiB sanity limit

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum MediaHeaderError {
    #[error("buffer too short: needed {needed} bytes, had {available}")]
    BufferTooShort { needed: usize, available: usize },
    #[error("unsupported media header version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown codec identifier: {0}")]
    UnknownCodec(u8),
    #[error("video frame payload exceeds safety limit: {0} bytes")]
    FrameTooLarge(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum AudioCodecId {
    Opus = 0,
}

impl TryFrom<u8> for AudioCodecId {
    type Error = MediaHeaderError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Opus),
            other => Err(MediaHeaderError::UnknownCodec(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VideoCodecId {
    H264 = 0,
    Hevc = 1,
    Av1 = 2,
}

#[cfg(feature = "wire")]
impl VideoCodecId {
    /// Converts this binary media codec identifier to its Protobuf wire enum.
    pub const fn to_wire(self) -> wire::VideoCodec {
        match self {
            Self::H264 => wire::VideoCodec::H264,
            Self::Hevc => wire::VideoCodec::Hevc,
            Self::Av1 => wire::VideoCodec::Av1,
        }
    }
}

#[cfg(feature = "wire")]
impl From<VideoCodecId> for wire::VideoCodec {
    fn from(codec: VideoCodecId) -> Self {
        codec.to_wire()
    }
}

#[cfg(feature = "wire")]
impl From<wire::VideoCodec> for VideoCodecId {
    fn from(codec: wire::VideoCodec) -> Self {
        match codec {
            wire::VideoCodec::H264 => Self::H264,
            wire::VideoCodec::Hevc => Self::Hevc,
            wire::VideoCodec::Av1 => Self::Av1,
        }
    }
}

impl TryFrom<u8> for VideoCodecId {
    type Error = MediaHeaderError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::H264),
            1 => Ok(Self::Hevc),
            2 => Ok(Self::Av1),
            other => Err(MediaHeaderError::UnknownCodec(other)),
        }
    }
}

/// Bitflags carried in the low 4 bits of [`AudioPacketHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct AudioFlags(u8);

impl AudioFlags {
    /// No flags set.
    pub const EMPTY: Self = Self(0);
    /// Stereo audio (otherwise mono).
    pub const STEREO: Self = Self(0x01);
    /// Screen or game audio track (otherwise voice microphone).
    pub const SCREEN_AUDIO: Self = Self(0x02);
    /// DTX / silence marker frame.
    pub const DTX: Self = Self(0x04);
    /// Sender detected speech in this frame (used by the SFU for active-speaker events).
    pub const SPEECH: Self = Self(0x08);

    /// Wraps raw wire flag bits, masking off the upper 4 bits that do not fit on the wire.
    pub const fn from_bits_truncate(bits: u8) -> Self {
        Self(bits & 0x0F)
    }

    /// Returns the raw 4-bit flags value.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for AudioFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for AudioFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Compact 18-byte binary header prepended to every audio QUIC datagram.
///
/// Layout (big-endian):
/// - byte 0: `(version << 4) | flags`
///   - flag bit 0 (`0x01`): stereo
///   - flag bit 1 (`0x02`): screen/game audio (0 = voice mic)
///   - flag bit 2 (`0x04`): DTX / silence marker
///   - flag bit 3 (`0x08`): the sender detected speech in this frame (drives the SFU's
///     active-speaker events; receivers ignore it)
/// - byte 1: `AudioCodecId`
/// - bytes 2..6: `track_id: u32`
/// - bytes 6..10: `seq: u32`
/// - bytes 10..18: `timestamp_us: u64`
///
/// ```
/// use entmoot_proto::media::{AudioCodecId, AudioFlags, AudioPacketHeader};
///
/// let hdr = AudioPacketHeader {
///     flags: AudioFlags::STEREO | AudioFlags::SPEECH,
///     codec: AudioCodecId::Opus,
///     track_id: 1,
///     seq: 42,
///     timestamp_us: 840_000,
/// };
/// let raw = hdr.to_bytes();
/// assert_eq!(AudioPacketHeader::decode(&mut &raw[..])?, hdr);
/// # Ok::<(), entmoot_proto::media::MediaHeaderError>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub flags: AudioFlags,
    pub codec: AudioCodecId,
    pub track_id: u32,
    pub seq: u32,
    pub timestamp_us: u64,
}

impl AudioPacketHeader {
    pub const ENCODED_LEN: usize = 18;

    /// Encodes the header into its fixed 18-byte big-endian wire representation.
    pub const fn to_bytes(&self) -> [u8; Self::ENCODED_LEN] {
        let ver_flags = (MEDIA_HEADER_VERSION << 4) | (self.flags.0 & 0x0F);
        let track = self.track_id.to_be_bytes();
        let seq = self.seq.to_be_bytes();
        let ts = self.timestamp_us.to_be_bytes();
        [
            ver_flags,
            self.codec as u8,
            track[0],
            track[1],
            track[2],
            track[3],
            seq[0],
            seq[1],
            seq[2],
            seq[3],
            ts[0],
            ts[1],
            ts[2],
            ts[3],
            ts[4],
            ts[5],
            ts[6],
            ts[7],
        ]
    }

    /// Writes the header to `dst`.
    pub fn encode(&self, dst: &mut impl BufMut) {
        dst.put_slice(&self.to_bytes());
    }

    /// Reads a header from the front of `src`. On error `src` may be partially consumed;
    /// drop the datagram.
    pub fn decode(src: &mut impl Buf) -> Result<Self, MediaHeaderError> {
        if src.remaining() < Self::ENCODED_LEN {
            return Err(MediaHeaderError::BufferTooShort {
                needed: Self::ENCODED_LEN,
                available: src.remaining(),
            });
        }
        let ver_flags = src.get_u8();
        let version = ver_flags >> 4;
        if version != MEDIA_HEADER_VERSION {
            return Err(MediaHeaderError::UnsupportedVersion(version));
        }
        let flags = AudioFlags::from_bits_truncate(ver_flags);
        let codec = AudioCodecId::try_from(src.get_u8())?;
        let track_id = src.get_u32();
        let seq = src.get_u32();
        let timestamp_us = src.get_u64();
        Ok(Self {
            flags,
            codec,
            track_id,
            seq,
            timestamp_us,
        })
    }
}

/// Bitflags carried in [`VideoGopHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct VideoGopFlags(u8);

impl VideoGopFlags {
    /// No flags set.
    pub const EMPTY: Self = Self(0);
    /// YUV 4:4:4 chroma format (otherwise 4:2:0).
    pub const CHROMA_444: Self = Self(0x01);
    /// Screen-share stream.
    pub const SCREEN_SHARE: Self = Self(0x02);
    /// Webcam stream.
    pub const WEBCAM: Self = Self(0x04);

    /// Wraps raw wire flag bits.
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Returns the raw flag byte.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for VideoGopFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for VideoGopFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// 20-byte header written once at the start of each MoQ-style GOP unidirectional QUIC stream.
/// Enables 100% zero-decode SFU passthrough routing without inspecting encoded bitstreams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoGopHeader {
    pub codec: VideoCodecId,
    pub layer_id: u8,
    pub flags: VideoGopFlags,
    pub track_id: u32,
    pub gop_id: u32,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
}

impl VideoGopHeader {
    pub const ENCODED_LEN: usize = 20;

    /// Encodes the header into its fixed 20-byte big-endian wire representation, with the
    /// trailing reserved `u16` set to zero.
    pub const fn to_bytes(&self) -> [u8; Self::ENCODED_LEN] {
        let track = self.track_id.to_be_bytes();
        let gop = self.gop_id.to_be_bytes();
        let w = self.width.to_be_bytes();
        let h = self.height.to_be_bytes();
        let fps = self.fps_num.to_be_bytes();
        [
            MEDIA_HEADER_VERSION,
            self.codec as u8,
            self.layer_id,
            self.flags.0,
            track[0],
            track[1],
            track[2],
            track[3],
            gop[0],
            gop[1],
            gop[2],
            gop[3],
            w[0],
            w[1],
            h[0],
            h[1],
            fps[0],
            fps[1],
            0,
            0,
        ]
    }

    /// Writes the header, with the trailing reserved `u16` set to zero.
    pub fn encode(&self, dst: &mut impl BufMut) {
        dst.put_slice(&self.to_bytes());
    }

    /// Reads a header from the front of `src`. On error `src` may be partially consumed;
    /// drop the stream.
    pub fn decode(src: &mut impl Buf) -> Result<Self, MediaHeaderError> {
        if src.remaining() < Self::ENCODED_LEN {
            return Err(MediaHeaderError::BufferTooShort {
                needed: Self::ENCODED_LEN,
                available: src.remaining(),
            });
        }
        let version = src.get_u8();
        if version != MEDIA_HEADER_VERSION {
            return Err(MediaHeaderError::UnsupportedVersion(version));
        }
        let codec = VideoCodecId::try_from(src.get_u8())?;
        let layer_id = src.get_u8();
        let flags = VideoGopFlags::from_bits(src.get_u8());
        let track_id = src.get_u32();
        let gop_id = src.get_u32();
        let width = src.get_u16();
        let height = src.get_u16();
        let fps_num = src.get_u16();
        let _reserved = src.get_u16();
        Ok(Self {
            codec,
            layer_id,
            flags,
            track_id,
            gop_id,
            width,
            height,
            fps_num,
        })
    }
}

/// Bitflags carried in [`VideoFrameHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(transparent)]
pub struct VideoFrameFlags(u16);

impl VideoFrameFlags {
    /// No flags set.
    pub const EMPTY: Self = Self(0);
    /// Instantaneous Decoder Refresh (IDR) keyframe.
    pub const KEYFRAME: Self = Self(0x0001);

    /// Wraps raw wire flag bits.
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Returns the raw 16-bit flags value.
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for VideoFrameFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for VideoFrameFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// 18-byte header prepended to each encoded video access unit inside a GOP stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameHeader {
    pub frame_idx: u16,
    pub flags: VideoFrameFlags,
    pub pts_us: u64,
    pub payload_len: u32,
}

impl VideoFrameHeader {
    pub const ENCODED_LEN: usize = 18;

    /// Encodes the header into its fixed 18-byte big-endian wire representation, with the
    /// trailing reserved `u16` set to zero.
    pub const fn to_bytes(&self) -> [u8; Self::ENCODED_LEN] {
        let idx = self.frame_idx.to_be_bytes();
        let flags = self.flags.0.to_be_bytes();
        let pts = self.pts_us.to_be_bytes();
        let len = self.payload_len.to_be_bytes();
        [
            idx[0], idx[1], flags[0], flags[1], pts[0], pts[1], pts[2], pts[3], pts[4], pts[5],
            pts[6], pts[7], len[0], len[1], len[2], len[3], 0, 0,
        ]
    }

    /// Writes the header, with the trailing reserved `u16` set to zero.
    pub fn encode(&self, dst: &mut impl BufMut) {
        dst.put_slice(&self.to_bytes());
    }

    /// Reads a header from the front of `src`. `src` is left untouched on
    /// [`MediaHeaderError::BufferTooShort`], and consumed past the header on
    /// [`MediaHeaderError::FrameTooLarge`]; on any error, drop the stream.
    pub fn decode(src: &mut impl Buf) -> Result<Self, MediaHeaderError> {
        if src.remaining() < Self::ENCODED_LEN {
            return Err(MediaHeaderError::BufferTooShort {
                needed: Self::ENCODED_LEN,
                available: src.remaining(),
            });
        }
        let frame_idx = src.get_u16();
        let flags = VideoFrameFlags::from_bits(src.get_u16());
        let pts_us = src.get_u64();
        let payload_len = src.get_u32();
        let _reserved = src.get_u16();
        if payload_len > MAX_VIDEO_FRAME_BYTES {
            return Err(MediaHeaderError::FrameTooLarge(payload_len));
        }
        Ok(Self {
            frame_idx,
            flags,
            pts_us,
            payload_len,
        })
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::*;

    #[test]
    fn audio_header_roundtrip() {
        let hdr = AudioPacketHeader {
            flags: AudioFlags::STEREO | AudioFlags::SCREEN_AUDIO,
            codec: AudioCodecId::Opus,
            track_id: 42,
            seq: 9001,
            timestamp_us: 1_234_567_890,
        };
        let mut buf = BytesMut::new();
        hdr.encode(&mut buf);
        assert_eq!(buf.len(), AudioPacketHeader::ENCODED_LEN);
        assert_eq!(&buf[..], &hdr.to_bytes());

        let decoded = AudioPacketHeader::decode(&mut buf).unwrap();
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn video_gop_and_frame_headers_roundtrip() {
        let gop = VideoGopHeader {
            codec: VideoCodecId::Av1,
            layer_id: 0,
            flags: VideoGopFlags::SCREEN_SHARE | VideoGopFlags::CHROMA_444,
            track_id: 7,
            gop_id: 12,
            width: 2560,
            height: 1440,
            fps_num: 60,
        };
        let frame = VideoFrameHeader {
            frame_idx: 0,
            flags: VideoFrameFlags::KEYFRAME,
            pts_us: 16_666,
            payload_len: 245_000,
        };

        let mut buf = BytesMut::new();
        gop.encode(&mut buf);
        frame.encode(&mut buf);
        assert_eq!(
            buf.len(),
            VideoGopHeader::ENCODED_LEN + VideoFrameHeader::ENCODED_LEN
        );
        assert_eq!(&buf[..VideoGopHeader::ENCODED_LEN], &gop.to_bytes());
        assert_eq!(&buf[VideoGopHeader::ENCODED_LEN..], &frame.to_bytes());

        let decoded_gop = VideoGopHeader::decode(&mut buf).unwrap();
        let decoded_frame = VideoFrameHeader::decode(&mut buf).unwrap();
        assert_eq!(decoded_gop, gop);
        assert_eq!(decoded_frame, frame);
    }

    fn audio_header() -> AudioPacketHeader {
        AudioPacketHeader {
            flags: AudioFlags::EMPTY,
            codec: AudioCodecId::Opus,
            track_id: 1,
            seq: 2,
            timestamp_us: 3,
        }
    }

    fn gop_header() -> VideoGopHeader {
        VideoGopHeader {
            codec: VideoCodecId::H264,
            layer_id: 0,
            flags: VideoGopFlags::EMPTY,
            track_id: 1,
            gop_id: 2,
            width: 640,
            height: 480,
            fps_num: 30,
        }
    }

    fn frame_header(payload_len: u32) -> VideoFrameHeader {
        VideoFrameHeader {
            frame_idx: 0,
            flags: VideoFrameFlags::EMPTY,
            pts_us: 0,
            payload_len,
        }
    }

    #[test]
    fn decode_rejects_short_buffers() {
        let mut buf = BytesMut::new();
        audio_header().encode(&mut buf);
        assert_eq!(
            AudioPacketHeader::decode(&mut &buf[..17]),
            Err(MediaHeaderError::BufferTooShort {
                needed: 18,
                available: 17
            })
        );

        let mut buf = BytesMut::new();
        gop_header().encode(&mut buf);
        assert_eq!(
            VideoGopHeader::decode(&mut &buf[..19]),
            Err(MediaHeaderError::BufferTooShort {
                needed: 20,
                available: 19
            })
        );

        assert_eq!(
            VideoFrameHeader::decode(&mut &[][..]),
            Err(MediaHeaderError::BufferTooShort {
                needed: 18,
                available: 0
            })
        );
    }

    #[test]
    fn decode_rejects_unsupported_version() {
        let mut buf = BytesMut::new();
        audio_header().encode(&mut buf);
        buf[0] = (1 << 4) | (buf[0] & 0x0F);
        assert_eq!(
            AudioPacketHeader::decode(&mut buf),
            Err(MediaHeaderError::UnsupportedVersion(1))
        );

        let mut buf = BytesMut::new();
        audio_header().encode(&mut buf);
        let future_ver = MEDIA_HEADER_VERSION + 1;
        buf[0] = (future_ver << 4) | (buf[0] & 0x0F);
        assert_eq!(
            AudioPacketHeader::decode(&mut buf),
            Err(MediaHeaderError::UnsupportedVersion(future_ver))
        );

        let mut buf = BytesMut::new();
        gop_header().encode(&mut buf);
        buf[0] = 0;
        assert_eq!(
            VideoGopHeader::decode(&mut buf),
            Err(MediaHeaderError::UnsupportedVersion(0))
        );
    }

    #[test]
    fn decode_rejects_unknown_codec() {
        let mut buf = BytesMut::new();
        audio_header().encode(&mut buf);
        buf[1] = 9;
        assert_eq!(
            AudioPacketHeader::decode(&mut buf),
            Err(MediaHeaderError::UnknownCodec(9))
        );

        let mut buf = BytesMut::new();
        gop_header().encode(&mut buf);
        buf[1] = 3;
        assert_eq!(
            VideoGopHeader::decode(&mut buf),
            Err(MediaHeaderError::UnknownCodec(3))
        );
    }

    #[test]
    fn frame_payload_limit_is_inclusive() {
        let mut buf = BytesMut::new();
        frame_header(MAX_VIDEO_FRAME_BYTES).encode(&mut buf);
        assert_eq!(
            VideoFrameHeader::decode(&mut buf).unwrap().payload_len,
            MAX_VIDEO_FRAME_BYTES
        );

        let mut buf = BytesMut::new();
        frame_header(MAX_VIDEO_FRAME_BYTES + 1).encode(&mut buf);
        assert_eq!(
            VideoFrameHeader::decode(&mut buf),
            Err(MediaHeaderError::FrameTooLarge(MAX_VIDEO_FRAME_BYTES + 1))
        );
    }

    #[cfg(feature = "wire")]
    #[test]
    fn video_codec_roundtrips_with_wire_enum() {
        for codec in [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1] {
            let wire_codec: wire::VideoCodec = codec.into();
            assert_eq!(wire_codec, codec.to_wire());
            assert_eq!(VideoCodecId::from(wire_codec), codec);
        }
    }
}
