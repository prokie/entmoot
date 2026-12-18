//! QUIC media transports shared with [`super::ClientSession`]: unreliable audio datagrams and
//! MoQ-style GOP-per-unidirectional-stream video transport.

use bytes::{Bytes, BytesMut};
use entmoot_proto::media::{AudioPacketHeader, VideoFrameHeader, VideoGopHeader};

use super::ClientError;

/// Cloneable handle for sending and receiving unreliable audio QUIC datagrams concurrently
/// with control-stream RPCs on [`super::ClientSession`].
#[derive(Clone)]
pub struct VoiceDatagramTransport {
    pub(super) connection: quinn::Connection,
}

impl VoiceDatagramTransport {
    /// Returns the maximum encoded audio payload size (excluding the 18-byte binary header)
    /// that currently fits inside a single QUIC datagram on this connection.
    pub fn max_audio_payload_bytes(&self) -> Option<usize> {
        self.connection
            .max_datagram_size()
            .and_then(|mtu| mtu.checked_sub(AudioPacketHeader::ENCODED_LEN))
    }

    /// Sends an encoded audio frame as an unreliable QUIC datagram (RFC 9221).
    pub fn send_audio_datagram(
        &self,
        header: AudioPacketHeader,
        opus_payload: &[u8],
    ) -> Result<(), ClientError> {
        send_audio_datagram_on(&self.connection, header, opus_payload)
    }

    /// Receives the next audio datagram from the SFU, returning its parsed header and payload slice.
    pub async fn recv_audio_datagram(&self) -> Result<(AudioPacketHeader, Bytes), ClientError> {
        recv_audio_datagram_on(&self.connection).await
    }
}

pub(super) fn send_audio_datagram_on(
    connection: &quinn::Connection,
    header: AudioPacketHeader,
    opus_payload: &[u8],
) -> Result<(), ClientError> {
    let mut buf = BytesMut::with_capacity(AudioPacketHeader::ENCODED_LEN + opus_payload.len());
    header.encode(&mut buf);
    buf.extend_from_slice(opus_payload);
    connection.send_datagram(buf.freeze())?;
    Ok(())
}

pub(super) async fn recv_audio_datagram_on(
    connection: &quinn::Connection,
) -> Result<(AudioPacketHeader, Bytes), ClientError> {
    let mut raw = connection.read_datagram().await?;
    let header = AudioPacketHeader::decode(&mut raw)?;
    Ok((header, raw))
}

/// Cloneable handle for publishing and receiving MoQ-style GOP-per-QUIC-uni-stream video frames
/// concurrently with control RPCs and audio datagrams.
#[derive(Clone)]
pub struct VideoStreamTransport {
    pub(super) connection: quinn::Connection,
}

impl VideoStreamTransport {
    /// Opens a fresh unidirectional QUIC stream for a new video GOP and writes its 20-byte
    /// [`VideoGopHeader`].
    pub async fn open_gop_stream(
        &self,
        header: VideoGopHeader,
    ) -> Result<VideoGopSender, ClientError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority((header.gop_id & 0x7FFF_FFFF) as i32);
        send.write_all(&header.to_bytes()).await?;
        Ok(VideoGopSender { send })
    }

    /// Accepts the next incoming unidirectional QUIC video GOP stream from the SFU and parses its
    /// 20-byte [`VideoGopHeader`].
    ///
    /// An error here may come from a single stream (reset or malformed header), not only from the
    /// connection. Long-running accept loops should use [`Self::accept_pending_gop_stream`] and
    /// [`PendingGopStream::read_header`] so one bad stream does not end the loop.
    pub async fn accept_gop_stream(&self) -> Result<VideoGopReceiver, ClientError> {
        self.accept_pending_gop_stream().await?.read_header().await
    }

    /// Accepts the next incoming unidirectional QUIC stream without reading its header.
    ///
    /// Returns an error only when the connection itself can no longer accept streams.
    pub async fn accept_pending_gop_stream(&self) -> Result<PendingGopStream, ClientError> {
        let recv = self.connection.accept_uni().await?;
        Ok(PendingGopStream { recv })
    }
}

/// Incoming GOP uni-stream whose [`VideoGopHeader`] has not been read yet.
pub struct PendingGopStream {
    recv: quinn::RecvStream,
}

impl PendingGopStream {
    /// Reads and parses the stream's 20-byte [`VideoGopHeader`].
    ///
    /// Errors affect only this stream: the SFU resets GOP streams it cancels, sometimes before
    /// the header is complete.
    pub async fn read_header(mut self) -> Result<VideoGopReceiver, ClientError> {
        let mut hdr_buf = [0u8; VideoGopHeader::ENCODED_LEN];
        if !read_exact_video(&mut self.recv, &mut hdr_buf).await? {
            return Err(ClientError::Disconnected);
        }
        let mut slice = hdr_buf.as_slice();
        let header = VideoGopHeader::decode(&mut slice)?;
        Ok(VideoGopReceiver {
            header,
            recv: self.recv,
        })
    }
}

/// Active publisher handle for writing encoded video frames into a single GOP QUIC uni-stream.
pub struct VideoGopSender {
    send: quinn::SendStream,
}

impl VideoGopSender {
    /// Writes one 18-byte [`VideoFrameHeader`] followed by its encoded access-unit payload bytes.
    pub async fn send_frame(
        &mut self,
        header: VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), ClientError> {
        if header.payload_len as usize != payload.len() {
            return Err(ClientError::VideoFrameLengthMismatch {
                expected: header.payload_len as usize,
                actual: payload.len(),
            });
        }
        self.send.write_all(&header.to_bytes()).await?;
        self.send.write_all(payload).await?;
        Ok(())
    }

    /// Gracefully finishes the GOP stream (called when rotating to the next keyframe/GOP).
    pub fn finish(mut self) {
        let _ = self.send.finish();
    }

    /// Immediately aborts the GOP stream (`RESET_STREAM`).
    pub fn reset(mut self) {
        let _ = self.send.reset(0u32.into());
    }
}

/// Active viewer handle for reading encoded video frames from a single incoming GOP QUIC stream.
pub struct VideoGopReceiver {
    header: VideoGopHeader,
    recv: quinn::RecvStream,
}

impl VideoGopReceiver {
    /// Returns the parsed 20-byte [`VideoGopHeader`] for this stream.
    pub const fn header(&self) -> VideoGopHeader {
        self.header
    }

    /// Reads the next encoded video frame from this GOP stream, returning `Ok(None)` on clean FIN.
    pub async fn recv_frame(&mut self) -> Result<Option<(VideoFrameHeader, Bytes)>, ClientError> {
        let mut hdr_buf = [0u8; VideoFrameHeader::ENCODED_LEN];
        if !read_exact_or_eof_video(&mut self.recv, &mut hdr_buf).await? {
            return Ok(None);
        }
        let mut slice = hdr_buf.as_slice();
        let frame_hdr = VideoFrameHeader::decode(&mut slice)?;

        let payload_len = frame_hdr.payload_len as usize;
        if payload_len == 0 {
            return Ok(Some((frame_hdr, Bytes::new())));
        }
        let first = self
            .recv
            .read_chunk(payload_len, true)
            .await?
            .ok_or(ClientError::Disconnected)?;
        if first.bytes.len() == payload_len {
            return Ok(Some((frame_hdr, first.bytes)));
        }
        let mut payload = BytesMut::with_capacity(payload_len.min(64 * 1024));
        payload.extend_from_slice(&first.bytes);
        while payload.len() < payload_len {
            let to_read = payload_len - payload.len();
            match self.recv.read_chunk(to_read, true).await? {
                Some(chunk) => payload.extend_from_slice(&chunk.bytes),
                None => return Err(ClientError::Disconnected),
            }
        }
        Ok(Some((frame_hdr, payload.freeze())))
    }
}

async fn read_exact_video(
    recv: &mut quinn::RecvStream,
    buf: &mut [u8],
) -> Result<bool, ClientError> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await? {
            Some(0) => continue,
            Some(n) => offset += n,
            None => return Ok(false),
        }
    }
    Ok(true)
}

async fn read_exact_or_eof_video(
    recv: &mut quinn::RecvStream,
    buf: &mut [u8],
) -> Result<bool, ClientError> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await? {
            Some(0) => continue,
            Some(n) => offset += n,
            None if offset == 0 => return Ok(false),
            None => return Err(ClientError::Disconnected),
        }
    }
    Ok(true)
}
