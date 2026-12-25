//! The reader of media messages (§2.3.2): a 4-byte length, the 12-byte header, the body.

use crate::frame::{Frame, FrameError, HEADER_LEN, Header, Limits};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// `len` bytes of a stream, the buffer grown as they come, not made at the length a peer
/// says before a byte of it has arrived (64 MB a stream, many streams at once: gigabytes
/// committed by one hostile peer). `None`: the stream ended or was reset first.
pub(crate) async fn read_len<R: AsyncRead + Unpin>(r: &mut R, len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(len.min(256 << 10));
    (&mut *r)
        .take(len as u64)
        .read_to_end(&mut out)
        .await
        .ok()?;
    (out.len() == len).then_some(out)
}

/// The length in front of a message; `None`: the stream ended or was reset.
pub(crate) async fn read_length<R: AsyncRead + Unpin>(r: &mut R) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).await.ok()?;
    Some(u32::from_le_bytes(b))
}

/// The message of `said` bytes after its length ([`read_length`]). Its header is checked
/// before anything is made for the body. `None`: the stream ended or was reset first. After
/// an error nothing more can be read from the stream: where the next message starts isn't
/// known.
pub(crate) async fn read_rest<R: AsyncRead + Unpin>(
    r: &mut R,
    said: u32,
    limits: &Limits,
) -> Option<Result<Frame, FrameError>> {
    let wrong = |needs: usize| Some(Err(FrameError::BadLength { said, needs }));
    if (said as usize) < HEADER_LEN {
        return wrong(HEADER_LEN);
    }
    let mut hb = [0u8; HEADER_LEN];
    r.read_exact(&mut hb).await.ok()?;
    let h = Header::parse(&hb);
    match h.check(limits) {
        Ok(n) if HEADER_LEN + n == said as usize => {}
        Ok(n) => return wrong(HEADER_LEN + n),
        Err(e) => return Some(Err(e)),
    }
    // (Each into a buffer of its own: the payload stays where it was read.)
    let ext = read_len(r, h.hdr_len as usize).await?;
    let payload = read_len(r, h.data_len as usize).await?;
    Some(Ok(Frame::from_parts(h, ext, payload)))
}

/// One message, its length included.
pub(crate) async fn read_message<R: AsyncRead + Unpin>(
    r: &mut R,
    limits: &Limits,
) -> Option<Result<Frame, FrameError>> {
    let said = read_length(r).await?;
    read_rest(r, said, limits).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::kind;
    use tokio::io::AsyncWriteExt as _;

    /// What the reader makes of `wire`, given in pieces of `piece` bytes, until its end or
    /// an error.
    fn read_all(wire: Vec<u8>, piece: usize) -> Vec<Result<Frame, FrameError>> {
        crate::quic::runtime().block_on(async move {
            let (mut w, mut r) = tokio::io::duplex(piece);
            let writer = tokio::spawn(async move {
                // (Fails once the reader gave up.)
                let _ = w.write_all(&wire).await;
            });
            let mut out = Vec::new();
            while let Some(m) = read_message(&mut r, &Limits::default()).await {
                let bad = m.is_err();
                out.push(m);
                if bad {
                    break;
                }
            }
            drop(r);
            writer.await.unwrap();
            out
        })
    }

    fn message(f: &Frame) -> Vec<u8> {
        let m = f.encode();
        [&(m.len() as u32).to_le_bytes()[..], &m].concat()
    }

    #[test]
    fn messages_come_whole_however_they_are_cut_up() {
        let frames = [
            Frame::text(kind::METADATA, 1, "<a/>"),
            Frame::text(kind::METADATA, 2, &"b".repeat(5000)),
            // No body at all.
            Frame {
                kind: kind::VIDEO,
                scrambled: false,
                version: 0,
                ext: Vec::new(),
                payload: Vec::new(),
            },
        ];
        let wire: Vec<u8> = frames.iter().flat_map(message).collect();
        for piece in [1, 3, 16, 1 << 16] {
            let got: Vec<_> = read_all(wire.clone(), piece)
                .into_iter()
                .map(Result::unwrap)
                .collect();
            assert_eq!(got, frames, "in pieces of {piece}");
        }
    }

    #[test]
    fn a_stream_cut_short_gives_no_part_of_a_message() {
        let wire = message(&Frame::text(kind::METADATA, 1, "<abc/>"));
        // In the length, the header and the body.
        for cut in [0, 2, 4, 10, 16, wire.len() - 1] {
            assert!(
                read_all(wire[..cut].to_vec(), 64).is_empty(),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn a_wrong_length_is_an_error_of_its_own() {
        let good = message(&Frame::text(kind::METADATA, 1, "<abc/>"));
        let needs = good.len() - 4;
        for said in [0, 5, 11, 12, needs as u32 - 1, needs as u32 + 1, u32::MAX] {
            let mut wire = good.clone();
            wire[..4].copy_from_slice(&said.to_le_bytes());
            let needs = if said < 12 { 12 } else { needs };
            let want: Vec<Result<Frame, FrameError>> =
                vec![Err(FrameError::BadLength { said, needs })];
            assert_eq!(read_all(wire, 64), want, "said to be {said}");
        }
    }

    #[test]
    fn a_header_over_the_limits_is_refused_before_its_body() {
        let mut wire = message(&Frame::text(kind::METADATA, 1, "<abc/>"));
        // The header's `data_len`.
        wire[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            read_all(wire, 64)[..],
            [Err(FrameError::TooLarge { .. })]
        ));
    }
}
