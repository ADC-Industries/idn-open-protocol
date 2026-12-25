//! The format's layout, for the decoder, the encoder and the GPU's encoder alike: the
//! macroblocks and their blocks (§3.2.3, §3.4.1), the headers and row chunks (§3.3), and
//! what a payload is checked for before it is read (§3.12.1).

use super::*;

/// Blocks of a macroblock as (plane, x offset, y offset).
pub(super) type BlockLayout = &'static [(usize, usize, usize)];

/// The macroblock columns and rows that cover a `w` × `h` picture.
pub(super) fn mb_counts(w: usize, h: usize) -> (usize, usize) {
    (w.div_ceil(16), h.div_ceil(16))
}

/// Plane `pl` is Cb or Cr (not Y or A).
#[inline(always)]
pub(super) fn is_chroma(pl: usize) -> bool {
    pl == 1 || pl == 2
}

impl Fourcc {
    /// The planes of a `w` × `h` picture in this layout, (width, height) each: Y, Cb and Cr
    /// subsampled as the layout says, and A the size of Y for layouts with alpha.
    pub fn plane_sizes(self, w: usize, h: usize) -> Vec<(usize, usize)> {
        let chroma = match self {
            Fourcc::Shq0 => (w.div_ceil(2), h.div_ceil(2)),
            Fourcc::Shq2 | Fourcc::Shq7 => (w.div_ceil(2), h),
            Fourcc::Shq4 | Fourcc::Shq9 => (w, h),
        };
        let mut sizes = vec![(w, h), chroma, chroma];
        if self.has_alpha() {
            sizes.push((w, h));
        }
        sizes
    }

    /// How many planes: 3, or 4 with alpha.
    pub(super) fn plane_count(self) -> usize {
        if self.has_alpha() { 4 } else { 3 }
    }

    /// Samples of plane `pl` per MB (width, height).
    #[inline]
    pub(super) fn mb_size(self, pl: usize) -> (usize, usize) {
        if !is_chroma(pl) {
            return (16, 16);
        }
        match self {
            Fourcc::Shq0 => (8, 8),
            Fourcc::Shq2 | Fourcc::Shq7 => (8, 16),
            Fourcc::Shq4 | Fourcc::Shq9 => (16, 16),
        }
    }

    /// The origin of MB `m` of row `r` in plane `pl` (in samples, before any half-size
    /// shift).
    #[inline]
    pub(super) fn mb_origin(self, pl: usize, m: usize, r: usize) -> (usize, usize) {
        let (mw, mh) = self.mb_size(pl);
        (mw * m, mh * r)
    }

    /// Colour then alpha blocks of one MB, in bitstream order (§3.4.1): (plane, dx, dy)
    /// relative to the MB's origin in that plane.
    pub(super) fn blocks(self) -> (BlockLayout, BlockLayout) {
        const Y: [(usize, usize, usize); 4] = [(0, 0, 0), (0, 8, 0), (0, 0, 8), (0, 8, 8)];
        const A: [(usize, usize, usize); 4] = [(3, 0, 0), (3, 8, 0), (3, 0, 8), (3, 8, 8)];
        const C420: [(usize, usize, usize); 6] = [Y[0], Y[1], Y[2], Y[3], (1, 0, 0), (2, 0, 0)];
        const C422: [(usize, usize, usize); 8] = [
            Y[0],
            Y[1],
            Y[2],
            Y[3],
            (1, 0, 0),
            (2, 0, 0),
            (1, 0, 8),
            (2, 0, 8),
        ];
        const C444: [(usize, usize, usize); 12] = [
            Y[0],
            Y[1],
            Y[2],
            Y[3],
            (1, 0, 0),
            (2, 0, 0),
            (1, 0, 8),
            (2, 0, 8),
            (1, 8, 0),
            (2, 8, 0),
            (1, 8, 8),
            (2, 8, 8),
        ];
        let colour: &[_] = match self {
            Fourcc::Shq0 => &C420,
            Fourcc::Shq2 | Fourcc::Shq7 => &C422,
            Fourcc::Shq4 | Fourcc::Shq9 => &C444,
        };
        (colour, if self.has_alpha() { &A } else { &[] })
    }

    /// The layout's digit in the new format's header: the FourCC's last character.
    fn digit(self) -> u8 {
        self.bytes()[3] - b'0'
    }
}

/// Bytes of the new format's header, before its row chunks.
const HEADER: usize = 8;

/// Bytes of the size in front of a row chunk or slice; the size counts them.
const SIZE_FIELD: usize = 3;

/// The largest row chunk or slice: its size field is 24 bits (§3.3.2, §3.11.2).
const MAX_CHUNK: usize = 0xff_ffff;

/// What ends a payload, after its last row chunk or slice.
pub(super) const TRAILER: [u8; 4] = [0; 4];

/// The new format's header for a `w` × `h` picture at quality `q` (1–99).
pub(super) fn new_header(
    fourcc: Fourcc,
    w: usize,
    h: usize,
    q: u8,
    high_precision: bool,
    short_dc: bool,
) -> [u8; HEADER] {
    let [w0, w1] = (w as u16).to_le_bytes();
    let [h0, h1] = (h as u16).to_le_bytes();
    let flags = if high_precision { 4 } else { 0 } | if short_dc { 3 } else { 0 };
    [100 + q, w0, w1, h0, h1, fourcc.digit() << 4, flags, 0]
}

/// The new format's flags, (short DC, high-precision source), of a payload [`row_chunks`]
/// has found long enough.
pub(super) fn header_flags(payload: &[u8]) -> (bool, bool) {
    (payload[6] & 3 != 0, payload[6] & 4 != 0)
}

/// The legacy format's header at quality `q` (50–99), one field: offset 4 (§3.11.2).
pub(super) fn legacy_header(q: u8) -> [u8; 4] {
    [q, 4, 0, 0]
}

/// The bytes a row chunk or slice of `len` coded bytes takes, its size field included.
pub(super) fn chunk_len(len: usize) -> usize {
    SIZE_FIELD + len
}

/// Whether `len` coded bytes fit a row chunk's or slice's size field.
pub(super) fn chunk_fits(len: usize) -> bool {
    chunk_len(len) <= MAX_CHUNK
}

/// Appends a row chunk or slice: its size, then its bits.
pub(super) fn push_chunk(out: &mut Vec<u8>, coded: &[u8]) {
    debug_assert!(chunk_fits(coded.len()));
    let size = chunk_len(coded.len()) as u32;
    out.extend_from_slice(&size.to_le_bytes()[..SIZE_FIELD]);
    out.extend_from_slice(coded);
}

/// Every MB row's chunk, located by its size (§3.3.2): rows are independent, so they can
/// then be decoded in parallel.
pub(super) fn row_chunks(payload: &[u8], rows: usize) -> Result<Vec<&[u8]>, DecodeError> {
    if payload.len() < HEADER || (payload.len() - HEADER) / 4 < rows {
        return Err(DecodeError::Truncated);
    }
    let mut chunks = Vec::with_capacity(rows);
    let mut pos = HEADER;
    for _ in 0..rows {
        if payload.len() - pos < SIZE_FIELD {
            return Err(DecodeError::Truncated);
        }
        let size = u24(&payload[pos..]);
        if size < 4 || size > payload.len() - pos {
            return Err(DecodeError::BadSize);
        }
        chunks.push(&payload[pos + SIZE_FIELD..pos + size]);
        pos += size;
    }
    Ok(chunks)
}

pub(super) fn u24(b: &[u8]) -> usize {
    b[0] as usize | (b[1] as usize) << 8 | (b[2] as usize) << 16
}

/// What a payload says it is, once [`check`] has passed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Checked {
    pub(super) fourcc: Fourcc,
    pub(super) w: usize,
    pub(super) h: usize,
    pub(super) format: Format,
    /// 1–99.
    pub(super) quality: u8,
}

/// The checks before anything of a payload is read or allocated for: the header's
/// fields, the picture's size against `limits`, and the first byte.
pub(super) fn check(
    p: &VideoParams,
    payload: &[u8],
    limits: &Limits,
) -> Result<Checked, DecodeError> {
    let fourcc = Fourcc::from_bytes(p.fourcc).ok_or(DecodeError::BadFourcc)?;
    if p.field_id > 3 {
        return Err(DecodeError::BadFieldId);
    }
    if p.width == 0 || p.height == 0 {
        return Err(DecodeError::BadDimensions);
    }
    if p.width > limits.max_width
        || p.height > limits.max_height
        || p.width as u64 * p.height as u64 > limits.max_pixels
    {
        return Err(DecodeError::TooLarge);
    }
    let (format, quality) = match *payload.first().ok_or(DecodeError::Truncated)? {
        // (Two fields in one payload are the legacy format's only.)
        101..=199 if p.field_id == 3 => return Err(DecodeError::BadFieldId),
        b0 @ 101..=199 => (Format::New, b0 - 100),
        b0 @ 50..=99 => (Format::Legacy, b0),
        _ => return Err(DecodeError::BadFirstByte),
    };
    Ok(Checked {
        fourcc,
        w: p.width as usize,
        h: p.height as usize,
        format,
        quality,
    })
}

/// Bit `k` set where `f[k]` isn't zero. On x86-64 four at a time with SSE2's compare and
/// movemask (the plain loop became variable 64-bit shifts, the hottest code of a
/// coefficient decode).
#[inline(always)]
pub(super) fn nonzero_mask(f: &[i32; 64]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: SSE2 is part of the x86-64 baseline; each load reads f[4c..4c+4].
    unsafe {
        use std::arch::x86_64::*;
        let z = _mm_setzero_si128();
        let mut zero = 0u64;
        for c in 0..16 {
            let x = _mm_loadu_si128(f.as_ptr().add(4 * c).cast());
            zero |= (_mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(x, z))) as u64) << (4 * c);
        }
        !zero
    }
    #[cfg(not(target_arch = "x86_64"))]
    f.iter()
        .enumerate()
        .fold(0u64, |m, (i, &l)| m | u64::from(l != 0) << i)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Fourcc; 5] = [
        Fourcc::Shq0,
        Fourcc::Shq2,
        Fourcc::Shq4,
        Fourcc::Shq7,
        Fourcc::Shq9,
    ];

    /// The blocks of an MB cover it, each sample of each plane once.
    #[test]
    fn blocks_cover_a_macroblock_once() {
        for (fourcc, colour, alpha) in [
            (Fourcc::Shq0, 6, 0),
            (Fourcc::Shq2, 8, 0),
            (Fourcc::Shq4, 12, 0),
            (Fourcc::Shq7, 8, 4),
            (Fourcc::Shq9, 12, 4),
        ] {
            let (c, a) = fourcc.blocks();
            assert_eq!((c.len(), a.len()), (colour, alpha), "{fourcc:?}");
            assert!(c.iter().all(|b| b.0 < 3) && a.iter().all(|b| b.0 == 3));
            for pl in 0..fourcc.plane_count() {
                let (mw, mh) = fourcc.mb_size(pl);
                let mut at: Vec<_> = c.iter().chain(a).filter(|b| b.0 == pl).collect();
                at.sort_by_key(|b| (b.2, b.1));
                let want: Vec<_> = (0..mh / 8)
                    .flat_map(|y| (0..mw / 8).map(move |x| (pl, 8 * x, 8 * y)))
                    .collect();
                assert!(at.into_iter().eq(&want), "{fourcc:?} plane {pl}");
            }
        }
    }

    /// Whole MBs cover every plane, and never by a whole MB too many.
    #[test]
    fn macroblocks_cover_the_planes() {
        for fourcc in ALL {
            for (w, h) in [(1, 1), (9, 7), (16, 16), (17, 33), (1918, 1078)] {
                let (cols, rows) = mb_counts(w, h);
                let sizes = fourcc.plane_sizes(w, h);
                assert_eq!(sizes.len(), fourcc.plane_count());
                for (pl, (pw, ph)) in sizes.into_iter().enumerate() {
                    let (x1, y1) = fourcc.mb_origin(pl, cols, rows);
                    let (x0, y0) = fourcc.mb_origin(pl, cols - 1, rows - 1);
                    assert!(x0 < pw && pw <= x1, "{fourcc:?} {w}x{h} plane {pl}");
                    assert!(y0 < ph && ph <= y1, "{fourcc:?} {w}x{h} plane {pl}");
                }
            }
        }
    }

    #[test]
    fn a_header_is_read_as_written() {
        for (hp, short) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut p = new_header(Fourcc::Shq7, 0x1234, 0x0567, 98, hp, short).to_vec();
            assert_eq!(p[..6], [198, 0x34, 0x12, 0x67, 0x05, 0x70]);
            assert_eq!(p[7], 0);
            assert_eq!(header_flags(&p), (short, hp));
            push_chunk(&mut p, &[1, 2]);
            push_chunk(&mut p, &[3]);
            p.extend_from_slice(&TRAILER);
            assert_eq!(row_chunks(&p, 2).unwrap(), [&[1u8, 2][..], &[3]]);
        }
    }

    /// The decoder and the coefficient reader refuse the same payloads the same way.
    #[test]
    fn payloads_are_refused_alike() {
        let good = VideoParams {
            fourcc: *b"SHQ2",
            width: 16,
            height: 16,
            field_id: 0,
        };
        let limits = Limits {
            max_width: 64,
            max_height: 64,
            max_pixels: 1024,
        };
        let new = [198u8];
        for (p, payload, want) in [
            (
                VideoParams {
                    fourcc: *b"SHQ1",
                    ..good
                },
                &new[..],
                DecodeError::BadFourcc,
            ),
            (
                VideoParams {
                    field_id: 4,
                    ..good
                },
                &new[..],
                DecodeError::BadFieldId,
            ),
            (
                VideoParams {
                    field_id: 3,
                    ..good
                },
                &new[..],
                DecodeError::BadFieldId,
            ),
            (
                VideoParams { width: 0, ..good },
                &new[..],
                DecodeError::BadDimensions,
            ),
            (
                VideoParams { width: 65, ..good },
                &new[..],
                DecodeError::TooLarge,
            ),
            (
                VideoParams {
                    width: 64,
                    height: 17,
                    ..good
                },
                &new[..],
                DecodeError::TooLarge,
            ),
            (good, &[][..], DecodeError::Truncated),
            (good, &new[..], DecodeError::Truncated),
            (good, &[100][..], DecodeError::BadFirstByte),
            (good, &[49][..], DecodeError::BadFirstByte),
            (good, &[200][..], DecodeError::BadFirstByte),
        ] {
            assert_eq!(decode(&p, payload, &limits).unwrap_err(), want, "{p:?}");
            let c = decode_coefficients(&p, payload, &limits).unwrap_err();
            assert_eq!(c, want, "{p:?}");
        }
        let c = decode_coefficients(&good, &[60], &limits).unwrap_err();
        assert_eq!(c, DecodeError::Unsupported);
    }
}
