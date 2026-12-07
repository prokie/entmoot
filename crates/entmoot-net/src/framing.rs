use bytes::{BufMut, BytesMut};
use prost::Message;
use quinn::{RecvStream, SendStream};
use thiserror::Error;

/// Safety cap for a single length-prefixed control Protobuf frame (4 MiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Stricter safety cap for unauthenticated handshake frames (`ClientHello` / `ClientAuth`, 16 KiB).
pub const MAX_HANDSHAKE_FRAME_BYTES: usize = 16 * 1024;

/// Initial buffer capacity pre-allocated before bytes actually arrive on the stream (8 KiB).
const INITIAL_FRAME_ALLOC_BYTES: usize = 8 * 1024;

/// Incremental read chunk size when reading framed payloads.
const READ_CHUNK_BYTES: usize = 8 * 1024;

/// Errors produced while reading or writing length-prefixed Protobuf frames over QUIC streams.
#[derive(Debug, Error)]
pub enum FramingError {
    /// Claimed or encoded frame length exceeded the allowed safety limit.
    #[error("control message too large: {size} bytes (max {max})")]
    FrameTooLarge {
        /// Frame size in bytes.
        size: usize,
        /// Configured upper bound in bytes.
        max: usize,
    },
    /// Stream reached EOF before a complete frame could be read.
    #[error("stream closed unexpectedly")]
    UnexpectedEof,
    /// QUIC stream write failed.
    #[error("QUIC write error: {0}")]
    Write(#[from] quinn::WriteError),
    /// QUIC stream read failed.
    #[error("QUIC read error: {0}")]
    Read(#[from] quinn::ReadError),
    /// Protobuf payload could not be decoded.
    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),
}

/// Writes a 4-byte big-endian length prefix followed by the Protobuf-encoded message.
pub async fn write_proto<M: Message>(send: &mut SendStream, msg: &M) -> Result<(), FramingError> {
    let payload_len = msg.encoded_len();
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge {
            size: payload_len,
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }

    let mut buf = BytesMut::with_capacity(4 + payload_len);
    buf.put_u32(payload_len as u32);
    msg.encode(&mut buf)
        .expect("BytesMut always grows to fit encoded_len");

    send.write_all(&buf).await?;
    Ok(())
}

/// Reads a single 4-byte length-prefixed Protobuf message from a QUIC stream up to
/// [`MAX_CONTROL_FRAME_BYTES`], allocating payload memory incrementally as bytes arrive.
pub async fn read_proto<M: Message + Default>(recv: &mut RecvStream) -> Result<M, FramingError> {
    read_proto_with_limit(recv, MAX_CONTROL_FRAME_BYTES).await
}

/// Reads a single 4-byte length-prefixed Protobuf message from a QUIC stream enforcing a custom
/// `max_bytes` upper bound and allocating incrementally so an attacker cannot force a large
/// upfront allocation with a 4-byte header alone.
pub async fn read_proto_with_limit<M: Message + Default>(
    recv: &mut RecvStream,
    max_bytes: usize,
) -> Result<M, FramingError> {
    let mut len_buf = [0u8; 4];
    read_exact_buf(recv, &mut len_buf).await?;

    let payload_len = u32::from_be_bytes(len_buf) as usize;
    if payload_len > max_bytes {
        return Err(FramingError::FrameTooLarge {
            size: payload_len,
            max: max_bytes,
        });
    }

    let mut payload = Vec::with_capacity(payload_len.min(INITIAL_FRAME_ALLOC_BYTES));
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    while payload.len() < payload_len {
        let to_read = (payload_len - payload.len()).min(READ_CHUNK_BYTES);
        match recv.read(&mut chunk[..to_read]).await? {
            Some(0) => continue,
            Some(n) => payload.extend_from_slice(&chunk[..n]),
            None => return Err(FramingError::UnexpectedEof),
        }
    }

    Ok(M::decode(payload.as_slice())?)
}

async fn read_exact_buf(recv: &mut RecvStream, buf: &mut [u8]) -> Result<(), FramingError> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await? {
            Some(0) => continue,
            Some(n) => offset += n,
            None => return Err(FramingError::UnexpectedEof),
        }
    }
    Ok(())
}
