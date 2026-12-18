use bytes::{Buf, BufMut};
use thiserror::Error;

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

impl From<VideoCodecId> for wire::VideoCodec {
    fn from(codec: VideoCodecId) -> Self {
        codec.to_wire()
    }
}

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub flags: u8,
    pub codec: AudioCodecId,
    pub track_id: u32,
    pub seq: u32,
    pub timestamp_us: u64,
}

impl AudioPacketHeader {
    pub const ENCODED_LEN: usize = 18;
    pub const FLAG_STEREO: u8 = 0x01;
    pub const FLAG_SCREEN_AUDIO: u8 = 0x02;
    pub const FLAG_DTX: u8 = 0x04;
    pub const FLAG_SPEECH: u8 = 0x08;

    /// Writes the header. Only the low four bits of `flags` fit on the wire.
    pub fn encode(&self, dst: &mut impl BufMut) {
        debug_assert_eq!(self.flags & !0x0F, 0, "audio flags use only bits 0-3");
        let ver_flags = (MEDIA_HEADER_VERSION << 4) | (self.flags & 0x0F);
        dst.put_u8(ver_flags);
        dst.put_u8(self.codec as u8);
        dst.put_u32(self.track_id);
        dst.put_u32(self.seq);
        dst.put_u64(self.timestamp_us);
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
        let flags = ver_flags & 0x0F;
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

/// 20-byte header written once at the start of each MoQ-style GOP unidirectional QUIC stream.
/// Enables 100% zero-decode SFU passthrough routing without inspecting encoded bitstreams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoGopHeader {
    pub codec: VideoCodecId,
    pub layer_id: u8,
    pub flags: u8,
    pub track_id: u32,
    pub gop_id: u32,
    pub width: u16,
    pub height: u16,
    pub fps_num: u16,
}

impl VideoGopHeader {
    pub const ENCODED_LEN: usize = 20;
    pub const FLAG_CHROMA_444: u8 = 0x01;
    pub const FLAG_SCREEN_SHARE: u8 = 0x02;
    pub const FLAG_WEBCAM: u8 = 0x04;

    /// Writes the header, with the trailing reserved `u16` set to zero.
    pub fn encode(&self, dst: &mut impl BufMut) {
        dst.put_u8(MEDIA_HEADER_VERSION);
        dst.put_u8(self.codec as u8);
        dst.put_u8(self.layer_id);
        dst.put_u8(self.flags);
        dst.put_u32(self.track_id);
        dst.put_u32(self.gop_id);
        dst.put_u16(self.width);
        dst.put_u16(self.height);
        dst.put_u16(self.fps_num);
        dst.put_u16(0); // reserved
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
        let flags = src.get_u8();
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

/// 18-byte header prepended to each encoded video access unit inside a GOP stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameHeader {
    pub frame_idx: u16,
    pub flags: u16,
    pub pts_us: u64,
    pub payload_len: u32,
}

impl VideoFrameHeader {
    pub const ENCODED_LEN: usize = 18;
    pub const FLAG_KEYFRAME: u16 = 0x0001;

    /// Writes the header, with the trailing reserved `u16` set to zero.
    pub fn encode(&self, dst: &mut impl BufMut) {
        dst.put_u16(self.frame_idx);
        dst.put_u16(self.flags);
        dst.put_u64(self.pts_us);
        dst.put_u32(self.payload_len);
        dst.put_u16(0); // reserved
    }

    /// Reads a header from the front of `src`. On error `src` has been consumed past the
    /// header; drop the stream.
    pub fn decode(src: &mut impl Buf) -> Result<Self, MediaHeaderError> {
        if src.remaining() < Self::ENCODED_LEN {
            return Err(MediaHeaderError::BufferTooShort {
                needed: Self::ENCODED_LEN,
                available: src.remaining(),
            });
        }
        let frame_idx = src.get_u16();
        let flags = src.get_u16();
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
            flags: AudioPacketHeader::FLAG_STEREO | AudioPacketHeader::FLAG_SCREEN_AUDIO,
            codec: AudioCodecId::Opus,
            track_id: 42,
            seq: 9001,
            timestamp_us: 1_234_567_890,
        };
        let mut buf = BytesMut::new();
        hdr.encode(&mut buf);
        assert_eq!(buf.len(), AudioPacketHeader::ENCODED_LEN);

        let decoded = AudioPacketHeader::decode(&mut buf).unwrap();
        assert_eq!(decoded, hdr);
    }

    #[test]
    fn video_gop_and_frame_headers_roundtrip() {
        let gop = VideoGopHeader {
            codec: VideoCodecId::Av1,
            layer_id: 0,
            flags: VideoGopHeader::FLAG_SCREEN_SHARE | VideoGopHeader::FLAG_CHROMA_444,
            track_id: 7,
            gop_id: 12,
            width: 2560,
            height: 1440,
            fps_num: 60,
        };
        let frame = VideoFrameHeader {
            frame_idx: 0,
            flags: VideoFrameHeader::FLAG_KEYFRAME,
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

        let decoded_gop = VideoGopHeader::decode(&mut buf).unwrap();
        let decoded_frame = VideoFrameHeader::decode(&mut buf).unwrap();
        assert_eq!(decoded_gop, gop);
        assert_eq!(decoded_frame, frame);
    }

    fn audio_header() -> AudioPacketHeader {
        AudioPacketHeader {
            flags: 0,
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
            flags: 0,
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
            flags: 0,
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

    #[test]
    fn video_codec_roundtrips_with_wire_enum() {
        for codec in [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1] {
            let wire_codec: wire::VideoCodec = codec.into();
            assert_eq!(wire_codec, codec.to_wire());
            assert_eq!(VideoCodecId::from(wire_codec), codec);
        }
    }
}
