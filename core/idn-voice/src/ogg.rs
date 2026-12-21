//! Ogg Opus (RFC 7845 in the Ogg pages of RFC 3533): a recording's Opus packets as a file
//! any player takes, written page by page so a long recording is never held whole.
//!
//! The `OpusHead` packet on the first page (beginning of stream), `OpusTags` on the
//! second, then the sound: packets in pages of at most a second, the last page flagged
//! end of stream. Each page's granule position is the samples (48 kHz) of every packet
//! ended on it or before, read from each packet's own TOC byte (10 and 20 ms packets may
//! be mixed), the pre-skip included as RFC 7845 counts it.
//!
//! A whole stream is made at once by [`encode`] (a recording sent to the site's bucket)
//! and read back into its packets by [`packets`].

use std::io;

/// The vendor string of the streams Voice writes (`OpusTags`).
pub const VENDOR: &str = "idn-voice";

/// The rate granule positions count in (Opus always decodes at 48 kHz here).
pub const RATE: u32 = 48_000;
/// The samples a decoder drops at the start (the encoder's look-ahead, 6.5 ms).
pub const PRE_SKIP: u16 = 312;
/// A page's sound at most before the next begins (a player seeks by pages).
const PAGE_SAMPLES: u64 = RATE as u64;
/// A page's bytes at most before the next begins (one packet may pass it).
const PAGE_BYTES: usize = 8192;
/// Lacing values a page holds at most.
const MAX_SEGMENTS: usize = 255;
/// The most samples one Opus packet holds (120 ms).
const MAX_PACKET_SAMPLES: u32 = 5760;

/// Header type flags: a packet going on from the page before, beginning and end of
/// stream. (Only an `OpusTags` packet too long for one page goes on to a next: one Opus
/// sound packet always fits a page.)
const GOES_ON: u8 = 0x01;
const FIRST: u8 = 0x02;
const LAST: u8 = 0x04;

/// The CRC-32 of Ogg pages: polynomial 0x04c11db7, no reflection, starting at 0, nothing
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

/// The samples (48 kHz) an Opus packet holds, from its TOC byte (RFC 6716 §3.1): the
/// frame length its configuration says times its frame count. `None` for a packet that
/// isn't one (empty, a code 3 packet without its count byte, more than 120 ms).
pub fn packet_samples(p: &[u8]) -> Option<u32> {
    let toc = *p.first()?;
    let config = toc >> 3;
    let frame = match config {
        // SILK: 10, 20, 40, 60 ms.
        0..=11 => [480, 960, 1920, 2880][(config % 4) as usize],
        // Hybrid: 10, 20 ms.
        12..=15 => [480, 960][(config % 2) as usize],
        // CELT: 2.5, 5, 10, 20 ms.
        _ => [120, 240, 480, 960][(config % 4) as usize],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*p.get(1)? & 0x3f),
    };
    let n = frame * frames;
    (n > 0 && n <= MAX_PACKET_SAMPLES).then_some(n)
}

/// Whether an Opus packet is coded in stereo (its TOC byte's `s` bit).
pub fn packet_stereo(p: &[u8]) -> bool {
    p.first().is_some_and(|t| t & 0x04 != 0)
}

/// The `OpusHead` packet (RFC 7845 §5.1): version 1, `channels` (1 or 2), the pre-skip,
/// 48 kHz input, no gain, channel mapping family 0.
pub fn opus_head(channels: u8) -> Vec<u8> {
    let mut h = Vec::with_capacity(19);
    h.extend_from_slice(b"OpusHead");
    h.push(1);
    h.push(channels.clamp(1, 2));
    h.extend_from_slice(&PRE_SKIP.to_le_bytes());
    h.extend_from_slice(&RATE.to_le_bytes());
    h.extend_from_slice(&0i16.to_le_bytes());
    h.push(0);
    h
}

/// The `OpusTags` packet (RFC 7845 §5.2): `vendor` and no comments.
pub fn opus_tags(vendor: &str) -> Vec<u8> {
    opus_tags_with(vendor, &[])
}

/// The `OpusTags` packet with `comments` (each `NAME=value`, such as chapters).
pub fn opus_tags_with(vendor: &str, comments: &[String]) -> Vec<u8> {
    let size: usize = comments.iter().map(|c| 4 + c.len()).sum();
    let mut t = Vec::with_capacity(16 + vendor.len() + size);
    t.extend_from_slice(b"OpusTags");
    t.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    t.extend_from_slice(vendor.as_bytes());
    t.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for c in comments {
        t.extend_from_slice(&(c.len() as u32).to_le_bytes());
        t.extend_from_slice(c.as_bytes());
    }
    t
}

/// The comments of an `OpusTags` packet (`NAME=value` each); `None` for one that isn't.
pub fn tag_comments(packet: &[u8]) -> Option<Vec<String>> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let all: &'a [u8] = b;
        if all.len() < n {
            return None;
        }
        let (a, rest) = all.split_at(n);
        *b = rest;
        Some(a)
    }
    fn len(b: &mut &[u8]) -> Option<usize> {
        let v = take(b, 4)?;
        Some(u32::from_le_bytes([v[0], v[1], v[2], v[3]]) as usize)
    }
    let mut b = packet.strip_prefix(b"OpusTags")?;
    let vendor = len(&mut b)?;
    take(&mut b, vendor)?;
    let n = len(&mut b)?;
    let mut out = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let l = len(&mut b)?;
        out.push(String::from_utf8_lossy(take(&mut b, l)?).into_owned());
    }
    Some(out)
}

/// The lacing values of a packet of `len` bytes: 255 for each whole 255 bytes, then the
/// rest (0 when it is a multiple of 255: a packet's end is a value below 255).
fn lacing(len: usize) -> impl Iterator<Item = u8> {
    std::iter::repeat_n(255u8, len / 255).chain(std::iter::once((len % 255) as u8))
}

/// One page (RFC 3533 §6) of whole `packets` (their lacing values 255 at most in all):
/// `flags` (beginning or end of stream), its granule position, the stream's serial and the
/// page's sequence number, its CRC computed.
pub fn page(flags: u8, granule: u64, serial: u32, seq: u32, packets: &[&[u8]]) -> Vec<u8> {
    let table: Vec<u8> = packets.iter().flat_map(|p| lacing(p.len())).collect();
    debug_assert!(table.len() <= MAX_SEGMENTS);
    raw_page(flags, granule, serial, seq, &table, &packets.concat())
}

/// One page of lacing values `table` (255 at most) over `body`, its CRC computed.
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

/// An Ogg Opus stream written as its packets come: [`Writer::new`] gives the two header
/// pages, [`Writer::push`] a page each time one is full, [`Writer::finish`] the last.
pub struct Writer {
    serial: u32,
    /// The next page's sequence number.
    seq: u32,
    /// Samples of every packet taken, the pre-skip's among them.
    granule: u64,
    /// The packets of the page being filled, its lacing values and its sound.
    waiting: Vec<Vec<u8>>,
    segments: usize,
    bytes: usize,
    samples: u64,
}

/// The pages of a header packet of any length from sequence number `seq`: 255 lacing
/// values a page, each page after the first flagged as going on with it (RFC 3533); a page
/// it doesn't end on carries no granule position (all ones). How many pages.
fn header_pages(serial: u32, seq: u32, packet: &[u8], out: &mut Vec<u8>) -> u32 {
    let table: Vec<u8> = lacing(packet.len()).collect();
    let (mut t, mut b, mut n) = (0usize, 0usize, 0u32);
    loop {
        let part = &table[t..(t + MAX_SEGMENTS).min(table.len())];
        let bytes: usize = part.iter().map(|&v| v as usize).sum();
        let ends = t + part.len() == table.len();
        let flags = if t > 0 { GOES_ON } else { 0 };
        let granule = if ends { 0 } else { u64::MAX };
        out.extend(raw_page(
            flags,
            granule,
            serial,
            seq + n,
            part,
            &packet[b..b + bytes],
        ));
        t += part.len();
        b += bytes;
        n += 1;
        if ends {
            return n;
        }
    }
}

impl Writer {
    /// A stream with serial number `serial` of `channels` (1 or 2), and its header pages.
    pub fn new(serial: u32, channels: u8, vendor: &str) -> (Writer, Vec<u8>) {
        Writer::with_tags(serial, channels, vendor, &[])
    }

    /// [`new`](Self::new) with `comments` in its `OpusTags` (chapters: any length, the
    /// packet over as many pages as it takes).
    pub fn with_tags(
        serial: u32,
        channels: u8,
        vendor: &str,
        comments: &[String],
    ) -> (Writer, Vec<u8>) {
        let mut head = page(FIRST, 0, serial, 0, &[&opus_head(channels)]);
        let pages = header_pages(serial, 1, &opus_tags_with(vendor, comments), &mut head);
        let w = Writer {
            serial,
            seq: 1 + pages,
            granule: 0,
            waiting: Vec::new(),
            segments: 0,
            bytes: 0,
            samples: 0,
        };
        (w, head)
    }

    /// Takes a packet; a page when the one being filled was full. A packet that isn't
    /// Opus ([`packet_samples`]) is left out.
    pub fn push(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let n = packet_samples(packet)?;
        let segments = packet.len() / 255 + 1;
        if segments > MAX_SEGMENTS {
            return None;
        }
        let full = self.segments + segments > MAX_SEGMENTS
            || self.bytes + packet.len() > PAGE_BYTES
            || self.samples >= PAGE_SAMPLES;
        let out = (full && !self.waiting.is_empty()).then(|| self.flush(0));
        self.waiting.push(packet.to_vec());
        self.segments += segments;
        self.bytes += packet.len();
        self.samples += u64::from(n);
        self.granule += u64::from(n);
        out
    }

    /// The last page, flagged end of stream (with no packet when none was taken).
    pub fn finish(mut self) -> Vec<u8> {
        self.flush(LAST)
    }

    /// The page being filled, its granule position the samples taken so far.
    fn flush(&mut self, flags: u8) -> Vec<u8> {
        let packets: Vec<&[u8]> = self.waiting.iter().map(Vec::as_slice).collect();
        let p = page(flags, self.granule, self.serial, self.seq, &packets);
        self.seq += 1;
        self.waiting.clear();
        (self.segments, self.bytes, self.samples) = (0, 0, 0);
        p
    }
}

/// Whether [`Writer::push`] takes `packet`: an Opus packet whose lacing fits a page.
fn takes(packet: &[u8]) -> bool {
    packet_samples(packet).is_some() && packet.len() / 255 < MAX_SEGMENTS
}

/// A whole Ogg Opus stream of `packets`, as [`Writer`] writes it page by page (serial
/// `serial`, `channels` 1 or 2), and how many packets it holds: those that aren't Opus
/// are left out, as the writer leaves them out.
pub fn encode<'a>(
    serial: u32,
    channels: u8,
    packets: impl IntoIterator<Item = &'a [u8]>,
) -> (Vec<u8>, usize) {
    let (mut w, mut out) = Writer::new(serial, channels, VENDOR);
    let mut n = 0;
    for p in packets {
        if !takes(p) {
            continue;
        }
        n += 1;
        if let Some(page) = w.push(p) {
            out.extend(page);
        }
    }
    out.extend(w.finish());
    (out, n)
}

/// The sound packets of an Ogg Opus stream, in order: its `OpusHead` and `OpusTags`
/// packets checked and left out, a packet carried on to the next page joined. A page
/// that isn't one, cut short or whose CRC doesn't match, a second stream in it, or no
/// Opus headers is `InvalidData`.
pub fn packets(mut b: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("ogg: {what}"));
    let mut all: Vec<Vec<u8>> = Vec::new();
    // A packet the last page carried on to this one.
    let mut part: Vec<u8> = Vec::new();
    let mut serial: Option<u32> = None;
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
        // (A page not flagged as going on with a packet: what the last left is lost.)
        if page[5] & 0x01 == 0 {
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
    if all.len() < 2 || !all[0].starts_with(b"OpusHead") || !all[1].starts_with(b"OpusTags") {
        return Err(bad("no OpusHead and OpusTags: not Ogg Opus"));
    }
    all.drain(..2);
    Ok(all)
}

/// Packets as a recording's frames: each its time from the start (ms), counted from the
/// samples of the packets before it (an Ogg stream keeps no pauses: they play back to
/// back), and the packet.
pub fn timed(packets: Vec<Vec<u8>>) -> Vec<(u32, Vec<u8>)> {
    let mut samples = 0u64;
    packets
        .into_iter()
        .map(|p| {
            let ms = (samples / u64::from(RATE / 1000)).min(u64::from(u32::MAX)) as u32;
            samples += u64::from(packet_samples(&p).unwrap_or(0));
            (ms, p)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Ogg CRC by the spec's description, bit by bit (no table): each byte XORed into
    /// the top of the register, shifted out MSB first with the polynomial 0x04c11db7.
    fn crc_by_hand(data: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in data {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04c1_1db7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    /// A page as read back: (flags, granule, serial, seq, lacing values, body).
    fn parse(p: &[u8]) -> (u8, u64, u32, u32, Vec<u8>, Vec<u8>) {
        assert_eq!(&p[..4], b"OggS");
        assert_eq!(p[4], 0, "version 0");
        let n = p[26] as usize;
        let table = p[27..27 + n].to_vec();
        let body = p[27 + n..].to_vec();
        assert_eq!(body.len(), table.iter().map(|&v| v as usize).sum::<usize>());
        (
            p[5],
            u64::from_le_bytes(p[6..14].try_into().unwrap()),
            u32::from_le_bytes(p[14..18].try_into().unwrap()),
            u32::from_le_bytes(p[18..22].try_into().unwrap()),
            table,
            body,
        )
    }

    /// Each page of a stream, in order.
    /// One page read back: its flags, granule, serial, sequence, lacing and body.
    type Page = (u8, u64, u32, u32, Vec<u8>, Vec<u8>);

    fn pages(mut b: &[u8]) -> Vec<Page> {
        let mut out = Vec::new();
        while !b.is_empty() {
            let n = b[26] as usize;
            let len = 27 + n + b[27..27 + n].iter().map(|&v| v as usize).sum::<usize>();
            out.push(parse(&b[..len]));
            b = &b[len..];
        }
        out
    }

    /// A CELT packet of `ms` (10 or 20) and `len` bytes.
    fn celt(ms: u32, len: usize) -> Vec<u8> {
        // Configs 30 (10 ms) and 31 (20 ms), mono, one frame.
        let config: u8 = if ms == 10 { 30 } else { 31 };
        let mut p = vec![config << 3];
        p.resize(len.max(1), 0x55);
        p
    }

    #[test]
    fn the_crc_is_the_spec_s() {
        // The check value of this CRC (init 0, no reflection, no final XOR) for "123456789".
        assert_eq!(crc_by_hand(b"123456789"), 0x89a1_897f);
        assert_eq!(crc32(b"123456789"), 0x89a1_897f);
        let all: Vec<u8> = (0..=255u8).collect();
        let cases: [&[u8]; 4] = [b"", b"OggS", &[0xff; 300], &all];
        for data in cases {
            assert_eq!(crc32(data), crc_by_hand(data));
        }
        // A page's CRC is over the page with its CRC field zero.
        let mut p = page(FIRST, 0, 7, 0, &[&opus_head(1)]);
        let stored = u32::from_le_bytes(p[22..26].try_into().unwrap());
        p[22..26].copy_from_slice(&[0; 4]);
        assert_eq!(stored, crc_by_hand(&p));
    }

    #[test]
    fn the_header_pages_are_laid_out_as_rfc_7845_says() {
        let (_, head) = Writer::new(0x1234_5678, 2, "idn-voice");
        let ps = pages(&head);
        assert_eq!(ps.len(), 2);
        let (flags, granule, serial, seq, table, body) = &ps[0];
        assert_eq!(
            (*flags, *granule, *serial, *seq),
            (FIRST, 0, 0x1234_5678, 0)
        );
        assert_eq!(table, &[19]);
        assert_eq!(&body[..8], b"OpusHead");
        assert_eq!(body[8], 1, "version");
        assert_eq!(body[9], 2, "channels");
        assert_eq!(u16::from_le_bytes([body[10], body[11]]), 312);
        assert_eq!(u32::from_le_bytes(body[12..16].try_into().unwrap()), 48_000);
        assert_eq!(&body[16..18], &[0, 0], "gain");
        assert_eq!(body[18], 0, "mapping family");
        let (flags, granule, _, seq, table, body) = &ps[1];
        assert_eq!((*flags, *granule, *seq), (0, 0, 1));
        assert_eq!(table, &[body.len() as u8]);
        assert_eq!(&body[..8], b"OpusTags");
        assert_eq!(u32::from_le_bytes(body[8..12].try_into().unwrap()), 9);
        assert_eq!(&body[12..21], b"idn-voice");
        assert_eq!(&body[21..], &[0, 0, 0, 0], "no comments");
        // Mono.
        let (_, head) = Writer::new(1, 1, "v");
        assert_eq!(pages(&head)[0].5[9], 1);
    }

    #[test]
    fn packet_lengths_come_from_the_toc_byte() {
        assert_eq!(packet_samples(&celt(10, 40)), Some(480));
        assert_eq!(packet_samples(&celt(20, 60)), Some(960));
        // SILK 60 ms (config 3), hybrid 10 ms (config 12), CELT 2.5 ms (config 16).
        assert_eq!(packet_samples(&[3 << 3]), Some(2880));
        assert_eq!(packet_samples(&[12 << 3]), Some(480));
        assert_eq!(packet_samples(&[16 << 3]), Some(120));
        // Two frames (codes 1 and 2), and code 3 with its count byte.
        assert_eq!(packet_samples(&[(31 << 3) | 1, 0]), Some(1920));
        assert_eq!(packet_samples(&[(31 << 3) | 2, 0]), Some(1920));
        assert_eq!(packet_samples(&[(30 << 3) | 3, 4]), Some(1920));
        // Not Opus: empty, code 3 without its count, no frames, more than 120 ms.
        assert_eq!(packet_samples(&[]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 3]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 3, 0]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 3, 7]), None);
        assert!(packet_stereo(&[(31 << 3) | 4]) && !packet_stereo(&celt(20, 3)));
    }

    #[test]
    fn granule_positions_count_each_packet_s_own_length() {
        // 20 ms packets: 960 samples each.
        let (mut w, _) = Writer::new(1, 1, "v");
        for _ in 0..10 {
            assert!(w.push(&celt(20, 50)).is_none());
        }
        let (flags, granule, _, seq, table, _) = parse(&w.finish());
        assert_eq!((flags, granule, seq), (LAST, 9600, 2));
        assert_eq!(table, vec![50; 10]);
        // 10 ms packets, and a mix: 480 each, then 960 each.
        let (mut w, _) = Writer::new(1, 1, "v");
        for _ in 0..4 {
            w.push(&celt(10, 30));
        }
        for _ in 0..3 {
            w.push(&celt(20, 30));
        }
        assert_eq!(parse(&w.finish()).1, 4 * 480 + 3 * 960);
        // Past a second a page ends: each page's granule is every packet's so far.
        let (mut w, _) = Writer::new(1, 1, "v");
        let mut out = Vec::new();
        for _ in 0..120 {
            if let Some(p) = w.push(&celt(10, 20)) {
                out.extend(p);
            }
        }
        out.extend(w.finish());
        let ps = pages(&out);
        assert_eq!(ps.len(), 2);
        assert_eq!((ps[0].0, ps[0].1, ps[0].3), (0, 48_000, 2));
        assert_eq!((ps[1].0, ps[1].1, ps[1].3), (LAST, 120 * 480, 3));
        // A packet that isn't Opus is left out and counts nothing.
        let (mut w, _) = Writer::new(1, 1, "v");
        w.push(&[]);
        w.push(&celt(20, 10));
        assert_eq!(parse(&w.finish()).1, 960);
    }

    #[test]
    fn packets_of_255_and_600_bytes_are_laced() {
        assert_eq!(lacing(255).collect::<Vec<_>>(), [255, 0]);
        assert_eq!(lacing(600).collect::<Vec<_>>(), [255, 255, 90]);
        assert_eq!(lacing(0).collect::<Vec<_>>(), [0]);
        let (mut w, _) = Writer::new(1, 1, "v");
        let (a, b) = (celt(20, 255), celt(20, 600));
        w.push(&a);
        w.push(&b);
        let (_, _, _, _, table, body) = parse(&w.finish());
        assert_eq!(table, [255, 0, 255, 255, 90]);
        assert_eq!(&body[..255], &a[..]);
        assert_eq!(&body[255..], &b[..]);
        // A page holds 255 lacing values at most: the next packet starts the next page.
        // (2.5 ms packets of 2 bytes: one lacing value each, far from a second or the
        // page's bytes.)
        let (mut w, _) = Writer::new(1, 1, "v");
        let mut out = Vec::new();
        for _ in 0..300 {
            if let Some(p) = w.push(&[16 << 3, 0]) {
                out.extend(p);
            }
        }
        out.extend(w.finish());
        let ps = pages(&out);
        assert_eq!(ps.len(), 2);
        assert_eq!((ps[0].4.len(), ps[0].1), (255, 255 * 120));
        assert_eq!((ps[1].4.len(), ps[1].1), (45, 300 * 120));
    }

    #[test]
    fn only_the_last_page_ends_the_stream() {
        let (mut w, head) = Writer::new(1, 1, "v");
        let mut out = head;
        for _ in 0..300 {
            if let Some(p) = w.push(&celt(20, 100)) {
                out.extend(p);
            }
        }
        out.extend(w.finish());
        let ps = pages(&out);
        assert!(ps.len() > 3);
        let ends: Vec<bool> = ps.iter().map(|p| p.0 & LAST != 0).collect();
        assert_eq!(ends.iter().filter(|e| **e).count(), 1);
        assert!(ends.last().copied().unwrap());
        assert_eq!(ps.iter().filter(|p| p.0 & FIRST != 0).count(), 1);
        assert!(ps[0].0 & FIRST != 0);
        // Sequence numbers one by one from 0.
        for (i, p) in ps.iter().enumerate() {
            assert_eq!(p.3 as usize, i);
        }
        assert_eq!(ps.last().unwrap().1, 300 * 960);
        // No packet at all: an empty last page, still flagged.
        let (w, _) = Writer::new(1, 1, "v");
        let (flags, granule, _, seq, table, _) = parse(&w.finish());
        assert_eq!((flags, granule, seq, table.len()), (LAST, 0, 2, 0));
    }

    /// Comments in `OpusTags`, many enough to go over several pages, read back; the
    /// sound's pages are numbered on after them.
    #[test]
    fn tags_go_over_pages() {
        let comments: Vec<String> = (1..=2000)
            .map(|i| format!("CHAPTER{i:03}NAME=someone talking in a channel {i}"))
            .collect();
        let (mut w, head) = Writer::with_tags(5, 1, "v", &comments);
        let ps = pages(&head);
        assert!(ps.len() > 2, "{}", ps.len());
        assert_eq!(ps[1].0, 0);
        assert!(ps[2..].iter().all(|p| p.0 & GOES_ON != 0));
        assert_eq!(ps[1].1, u64::MAX);
        assert_eq!(ps.last().unwrap().1, 0);
        let mut out = head;
        w.push(&celt(20, 30));
        out.extend(w.finish());
        let all = pages(&out);
        for (i, p) in all.iter().enumerate() {
            assert_eq!(p.3 as usize, i);
        }
        assert_eq!(packets(&out).unwrap().len(), 1);
        // The tags' pages hold that packet alone: the comments as written.
        let tags: Vec<u8> = ps[1..].iter().flat_map(|p| p.5.clone()).collect();
        assert_eq!(tag_comments(&tags).unwrap(), comments);
        assert_eq!(tag_comments(&opus_tags("v")).unwrap(), Vec::<String>::new());
        assert!(tag_comments(b"OpusHead").is_none());
    }

    /// A stream made whole reads back to the same packets: headers left out, a packet of
    /// several pages' lacing joined, packets that aren't Opus never in it; damage is
    /// refused.
    #[test]
    fn a_stream_reads_back_to_its_packets() {
        let mut list: Vec<Vec<u8>> = Vec::new();
        for i in 0..150u8 {
            let mut p = celt(20, 40 + usize::from(i));
            p[1] = i;
            list.push(p);
        }
        list.push(celt(10, 600));
        let with_junk: Vec<&[u8]> = list
            .iter()
            .map(Vec::as_slice)
            .chain([&b""[..], &[(31 << 3) | 3][..]])
            .collect();
        let (file, n) = encode(7, 1, with_junk);
        assert_eq!(n, list.len());
        assert!(pages(&file).len() > 3);
        assert_eq!(packets(&file).unwrap(), list);
        // Their times: 20 ms each, from 0.
        let t = timed(packets(&file).unwrap());
        assert_eq!((t[0].0, t[1].0, t[149].0, t[150].0), (0, 20, 2980, 3000));
        // No packet: the headers alone.
        let (empty, n) = encode(1, 2, std::iter::empty::<&[u8]>());
        assert_eq!(n, 0);
        assert!(packets(&empty).unwrap().is_empty());
        // A byte changed, a stream cut short, not Ogg: refused.
        let mut bent = file.clone();
        let last = bent.len() - 1;
        bent[last] ^= 1;
        assert_eq!(
            packets(&bent).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(packets(&file[..file.len() - 3]).is_err());
        assert!(packets(b"RIFF....WAVE").is_err());
        // Two streams one after the other: refused.
        let (other, _) = encode(8, 1, [celt(20, 10).as_slice()]);
        let mut two = file.clone();
        two.extend(other);
        assert!(packets(&two).is_err());
    }
}
