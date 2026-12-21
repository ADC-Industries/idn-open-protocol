//! Whole Ogg Opus streams (RFC 7845 in the Ogg pages of RFC 3533) made at once from coded
//! packets, and read back: a stretch of sound coded on its own that any player decodes
//! by itself to exactly that stretch. The header says how many samples to drop at the
//! start (`pre_skip`: the encoder's look-ahead and any sound coded before the stretch, so
//! the decoder has settled by its first sample), and the last page's granule position
//! says where it ends (the samples past it in the last packet are dropped).
//!
//! Pure Rust: the pages, their CRC and the two header packets; the coding is
//! [`crate::opus`]'s.

use std::io;

/// The rate granule positions count in: Opus always decodes at 48 kHz here.
pub const RATE: u32 = 48_000;
/// A page holds about this much sound at most before the next begins (a player seeks by
/// pages).
const PAGE_SAMPLES: u64 = RATE as u64;
/// Lacing values a page holds at most.
const MAX_SEGMENTS: usize = 255;

/// Header type flags: a packet going on from the page before, beginning and end of
/// stream.
const GOES_ON: u8 = 0x01;
const FIRST: u8 = 0x02;
const LAST: u8 = 0x04;

/// The CRC-32 of Ogg pages: polynomial 0x04c11db7, not reflected, starting at 0, nothing
/// XORed at the end.
const CRC_TABLE: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut b = 0;
        while b < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04c1_1db7
            } else {
                r << 1
            };
            b += 1;
        }
        t[i] = r;
        i += 1;
    }
    t
};

/// The Ogg CRC-32 of `data`.
pub fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |crc, b| {
        (crc << 8) ^ CRC_TABLE[((crc >> 24) as u8 ^ b) as usize]
    })
}

/// The `OpusHead` packet (RFC 7845 §5.1): version 1, `channels` (1 or 2), `pre_skip`
/// samples dropped at the start, 48 kHz input, no gain, channel mapping family 0.
pub fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
    let mut h = Vec::with_capacity(19);
    h.extend_from_slice(b"OpusHead");
    h.push(1);
    h.push(channels.clamp(1, 2));
    h.extend_from_slice(&pre_skip.to_le_bytes());
    h.extend_from_slice(&RATE.to_le_bytes());
    h.extend_from_slice(&0i16.to_le_bytes());
    h.push(0);
    h
}

/// The `OpusTags` packet (RFC 7845 §5.2): `vendor` and no comments.
pub fn opus_tags(vendor: &str) -> Vec<u8> {
    let mut t = Vec::with_capacity(16 + vendor.len());
    t.extend_from_slice(b"OpusTags");
    t.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    t.extend_from_slice(vendor.as_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());
    t
}

/// The lacing values of a packet of `len` bytes: 255 for each whole 255 bytes, then the
/// rest (0 when it is a multiple of 255: a packet ends on a value below 255).
fn lacing(len: usize) -> impl Iterator<Item = u8> {
    std::iter::repeat_n(255u8, len / 255).chain(std::iter::once((len % 255) as u8))
}

/// One page of lacing values `table` (255 at most) over `body`, its CRC worked out.
fn raw_page(flags: u8, granule: u64, serial: u32, seq: u32, table: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(27 + table.len() + body.len());
    out.extend_from_slice(b"OggS");
    out.push(0);
    out.push(flags);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.push(table.len() as u8);
    out.extend_from_slice(table);
    out.extend_from_slice(body);
    let crc = crc32(&out);
    out[22..26].copy_from_slice(&crc.to_le_bytes());
    out
}

/// A whole stream of `channels` (1 or 2) with serial number `serial`: its `OpusHead`
/// (with `pre_skip`) and `OpusTags` (`vendor`) pages, then `packets` (each with its
/// samples at 48 kHz, as [`crate::opus::packet_samples`] reads them) in pages of about a
/// second, the last flagged end of stream with granule position `end` (the samples the
/// decoder gives, the pre-skip among them, before it stops).
///
/// Refused: no packet, a packet too long for a page (255 lacing values), or an `end` that
/// trims more than the last page holds, or isn't past the pre-skip: a decoder would then
/// have no rule for it (RFC 7845 §4.4–4.5).
pub fn stream(
    channels: u8,
    pre_skip: u16,
    serial: u32,
    vendor: &str,
    packets: &[(Vec<u8>, u32)],
    end: u64,
) -> io::Result<Vec<u8>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("ogg: {what}"));
    if packets.is_empty() {
        return Err(bad("no sound"));
    }
    let mut out = raw_page(
        FIRST,
        0,
        serial,
        0,
        &lacing(19).collect::<Vec<_>>(),
        &opus_head(channels, pre_skip),
    );
    let tags = opus_tags(vendor);
    let table: Vec<u8> = lacing(tags.len()).collect();
    if table.len() > MAX_SEGMENTS {
        return Err(bad("a vendor name too long"));
    }
    out.extend(raw_page(0, 0, serial, 1, &table, &tags));
    // The pages of sound: (first packet, packets) each.
    let mut pages: Vec<(usize, usize)> = Vec::new();
    let (mut start, mut segments, mut samples) = (0usize, 0usize, 0u64);
    for (i, (p, n)) in packets.iter().enumerate() {
        let need = p.len() / 255 + 1;
        if need > MAX_SEGMENTS {
            return Err(bad("a packet too long for a page"));
        }
        if i > start && (segments + need > MAX_SEGMENTS || samples >= PAGE_SAMPLES) {
            pages.push((start, i - start));
            (start, segments, samples) = (i, 0, 0);
        }
        segments += need;
        samples += u64::from(*n);
    }
    pages.push((start, packets.len() - start));
    let total: u64 = packets.iter().map(|(_, n)| u64::from(*n)).sum();
    let (first, count) = *pages.last().unwrap_or(&(0, 0));
    let last_holds: u64 = packets[first..first + count]
        .iter()
        .map(|(_, n)| u64::from(*n))
        .sum();
    if end > total || end + last_holds < total || end <= u64::from(pre_skip) {
        return Err(bad("an end outside the last page"));
    }
    let mut granule = 0u64;
    let last = pages.len() - 1;
    for (k, (first, count)) in pages.into_iter().enumerate() {
        let these = &packets[first..first + count];
        granule += these.iter().map(|(_, n)| u64::from(*n)).sum::<u64>();
        let table: Vec<u8> = these.iter().flat_map(|(p, _)| lacing(p.len())).collect();
        let body: Vec<u8> = these.iter().flat_map(|(p, _)| p.iter().copied()).collect();
        let (flags, g) = if k == last { (LAST, end) } else { (0, granule) };
        out.extend(raw_page(flags, g, serial, 2 + k as u32, &table, &body));
    }
    Ok(out)
}

/// An Ogg Opus stream read back ([`read`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Read {
    pub channels: u8,
    pub pre_skip: u16,
    pub serial: u32,
    /// The sound's packets, in order.
    pub packets: Vec<Vec<u8>>,
    /// The last page's granule position, and whether it was flagged end of stream.
    pub end: u64,
    pub ended: bool,
    /// Each page's header flags, granule position and sequence number, in order.
    pub pages: Vec<(u8, u64, u32)>,
}

/// The Ogg Opus stream in `b` read back: its header's channels and pre-skip, its packets
/// and its end. Refused: a page that isn't one or whose CRC doesn't match, more than one
/// stream, no `OpusHead` and `OpusTags` first.
pub fn read(mut b: &[u8]) -> io::Result<Read> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("ogg: {what}"));
    let mut all: Vec<Vec<u8>> = Vec::new();
    // A packet the last page went on with.
    let mut part: Vec<u8> = Vec::new();
    let mut serial: Option<u32> = None;
    let mut pages = Vec::new();
    while !b.is_empty() {
        if b.len() < 27 || &b[..4] != b"OggS" || b[4] != 0 {
            return Err(bad("not an Ogg page"));
        }
        let n = b[26] as usize;
        if b.len() < 27 + n {
            return Err(bad("a page cut short"));
        }
        let table = &b[27..27 + n];
        let len = 27 + n + table.iter().map(|&v| v as usize).sum::<usize>();
        if b.len() < len {
            return Err(bad("a page cut short"));
        }
        let page = &b[..len];
        let mut zeroed = page.to_vec();
        zeroed[22..26].fill(0);
        let crc = u32::from_le_bytes([page[22], page[23], page[24], page[25]]);
        if crc32(&zeroed) != crc {
            return Err(bad("a page's CRC doesn't match"));
        }
        let s = u32::from_le_bytes([page[14], page[15], page[16], page[17]]);
        if *serial.get_or_insert(s) != s {
            return Err(bad("more than one stream"));
        }
        let mut g = [0u8; 8];
        g.copy_from_slice(&page[6..14]);
        let seq = u32::from_le_bytes([page[18], page[19], page[20], page[21]]);
        pages.push((page[5], u64::from_le_bytes(g), seq));
        if page[5] & GOES_ON == 0 {
            part.clear();
        }
        let mut at = 27 + n;
        for &v in table {
            part.extend_from_slice(&page[at..at + v as usize]);
            at += v as usize;
            if v < 255 {
                all.push(std::mem::take(&mut part));
            }
        }
        b = &b[len..];
    }
    if all.len() < 2 || !all[0].starts_with(b"OpusHead") || all[0].len() < 19 {
        return Err(bad("no OpusHead: not Ogg Opus"));
    }
    if !all[1].starts_with(b"OpusTags") {
        return Err(bad("no OpusTags: not Ogg Opus"));
    }
    let head = all[0].clone();
    all.drain(..2);
    let (flags, end, _) = *pages.last().unwrap_or(&(0, 0, 0));
    Ok(Read {
        channels: head[9],
        pre_skip: u16::from_le_bytes([head[10], head[11]]),
        serial: serial.unwrap_or(0),
        packets: all,
        end,
        ended: flags & LAST != 0,
        pages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packets of 20 ms laid out in pages of about a second: the header pages first, the
    /// granule positions counting every packet's samples, the last page's the end asked
    /// for; read back as written.
    #[test]
    fn a_stream_is_laid_out_and_read_back() {
        let packets: Vec<(Vec<u8>, u32)> = (0..120u32)
            .map(|i| (vec![(i % 251) as u8; 100 + (i as usize % 300)], 960))
            .collect();
        let total = 120 * 960;
        let b = stream(2, 312 + 3840, 7, "test", &packets, total - 500).unwrap();
        let r = read(&b).unwrap();
        assert_eq!((r.channels, r.pre_skip, r.serial), (2, 4152, 7));
        assert_eq!(r.packets.len(), 120);
        assert_eq!(r.packets[5], packets[5].0);
        assert_eq!((r.end, r.ended), (total - 500, true));
        // Two header pages, then pages of at most about a second.
        assert_eq!(r.pages[0].0, FIRST);
        assert_eq!((r.pages[1].1, r.pages[2].1), (0, 48_000));
        assert!(r.pages.len() >= 5, "{:?}", r.pages);
        for (k, p) in r.pages.iter().enumerate() {
            assert_eq!(p.2, k as u32);
        }
        // An end that trims more than the last page, or not past the pre-skip: refused.
        assert!(stream(1, 312, 1, "t", &packets, 1000).is_err());
        assert!(stream(1, 312, 1, "t", &packets, 300).is_err());
        assert!(stream(1, 312, 1, "t", &packets, total + 1).is_err());
        assert!(stream(1, 312, 1, "t", &[], 0).is_err());
        // A changed byte is seen.
        let mut broken = b.clone();
        let n = broken.len();
        broken[n - 3] ^= 1;
        assert!(read(&broken).is_err());
    }
}
