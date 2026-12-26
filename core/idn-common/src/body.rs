//! The body of a message whose length came first: read into a buffer that grows as the bytes
//! arrive, not made at the length a peer says before a byte of it is here (many connections
//! at once, a few bytes each: gigabytes). The caller holds the length to its own limit
//! before.

use std::io::{self, Read};

/// What is made at the start, at most.
const FIRST: usize = 256 << 10;

/// The next `len` bytes of `r`; `UnexpectedEof` when it ends before.
pub fn read(r: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; len.min(FIRST)];
    let mut have = 0;
    loop {
        r.read_exact(&mut out[have..])?;
        have = out.len();
        if have == len {
            return Ok(out);
        }
        let next = len.min(have * 2);
        out.reserve_exact(next - have);
        out.resize(next, 0);
    }
}

/// [`read`] from an asynchronous stream.
#[cfg(feature = "tokio")]
pub async fn read_async<R: tokio::io::AsyncRead + Unpin>(
    r: &mut R,
    len: usize,
) -> io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let mut out = Vec::with_capacity(len.min(FIRST));
    (&mut *r).take(len as u64).read_to_end(&mut out).await?;
    if out.len() < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_comes_whole_and_nothing_after_it() {
        let wire: Vec<u8> = (0..FIRST * 5).map(|i| (i % 251) as u8).collect();
        for len in [0, 1, FIRST, FIRST + 1, FIRST * 4 + 3] {
            let mut r = &wire[..];
            assert!(read(&mut r, len).unwrap() == wire[..len], "{len}");
            assert_eq!(r.len(), wire.len() - len);
        }
    }

    /// A length alone, then the end: an error, with no more made than the first piece.
    #[test]
    fn a_length_with_no_body_is_an_error() {
        struct Asked(usize);
        impl Read for Asked {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.0 = self.0.max(b.len());
                Ok(0)
            }
        }
        let mut r = Asked(0);
        let e = read(&mut r, 1 << 40).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert!(r.0 <= FIRST);
        assert!(read(&mut &[1u8, 2][..], 3).is_err());
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn a_stream_s_body_the_same() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut r = &b"abcdef"[..];
            assert_eq!(read_async(&mut r, 4).await.unwrap(), b"abcd");
            assert_eq!(r, b"ef");
            let e = read_async(&mut r, 1 << 40).await.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        });
    }
}
