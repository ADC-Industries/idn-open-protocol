//! Voice over IDN's link (idn-voice.md §V.14), the bytes on its stream, for the server and
//! the handset library alike: one bidirectional stream, each way frames of a u32
//! little-endian length (of what follows), a kind byte ([`KIND_JSON`], [`KIND_SOUND`]) and
//! the payload. To the server a frame is at most [`MAX_FRAME`]; from it at most
//! [`MAX_FROM_SERVER`]. The stream ending before a frame's first byte is a clean end;
//! anywhere else, a frame cut short.

use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The ALPN Voice is offered under.
pub const ALPN: &str = "idn-voice/1";
/// A frame to the server (its kind byte and payload) at most: 64 KiB.
pub const MAX_FRAME: usize = 64 * 1024;
/// A frame from the server at most: a `history`, `missed`, or a large site's `presence`
/// or `hello` passes 64 KiB.
pub const MAX_FROM_SERVER: usize = 4 * 1024 * 1024;
/// The WebSocket's JSON message.
pub const KIND_JSON: u8 = 0;
/// The WebSocket's binary sound message.
pub const KIND_SOUND: u8 = 1;

/// A frame of `kind` and `payload`, ready to write; longer than `max`: `InvalidInput`.
pub fn frame(kind: u8, payload: &[u8], max: usize) -> io::Result<Vec<u8>> {
    let len = payload.len() + 1;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a link frame of {len} bytes (at most {max})"),
        ));
    }
    let mut b = Vec::with_capacity(4 + len);
    b.extend_from_slice(&(len as u32).to_le_bytes());
    b.push(kind);
    b.extend_from_slice(payload);
    Ok(b)
}

/// Writes one frame (at most `max`).
pub async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
    max: usize,
) -> io::Result<()> {
    w.write_all(&frame(kind, payload, max)?).await
}

/// Reads one frame: `(kind, payload)`; `None` where the stream ended between frames. Empty
/// or longer than `max`: `InvalidData`.
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
    max: usize,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read(&mut len[..1]).await? {
        0 => return Ok(None),
        _ => r.read_exact(&mut len[1..]).await?,
    };
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a link frame of {len} bytes (1 to {max})"),
        ));
    }
    // (The kind read on its own: the body then needs no shift.)
    let mut kind = [0u8; 1];
    r.read_exact(&mut kind).await?;
    let mut body = vec![0u8; len - 1];
    r.read_exact(&mut body).await?;
    Ok(Some((kind[0], body)))
}
