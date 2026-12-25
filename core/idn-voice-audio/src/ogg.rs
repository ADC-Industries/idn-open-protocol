//! Ogg Opus (RFC 7845 in the Ogg pages of RFC 3533): coded packets as a file any player
//! takes, and read back. One copy for all that writes or reads it: Voice's recordings and
//! exports, the media library's player and transcripts.
//!
//! The `OpusHead` packet on the first page (beginning of stream), `OpusTags` on the second,
//! then the sound, the last page flagged end of stream. Each page's granule position is the
//! samples (48 kHz) of every packet ended on it or before, the pre-skip among them.
//!
//! - [`Writer`] writes a stream page by page as its packets come, so a long recording is
//!   never held whole; each packet's length is read from its own TOC byte
//!   ([`packet_samples`]: 10 and 20 ms packets may be mixed).
//! - [`stream`] makes a stretch of sound coded on its own at once, that a player decodes to
//!   exactly that stretch: the header says how many samples to drop at the start (the
//!   encoder's look-ahead and any sound coded before the stretch, so the decoder has settled
//!   by its first sample), the last page's granule position where it ends (the samples past
//!   it in the last packet are dropped).
//! - [`read`] and [`packets`] read a whole stream back; [`page_at`] and [`Joiner`] one page
//!   at a time.
//!
//! Pure Rust: the coding is `opus`'s (the feature of that name).

use std::io;

/// The rate granule positions count in: Opus always decodes at 48 kHz here.
pub const RATE: u32 = 48_000;
/// The most samples one Opus packet holds (120 ms).
pub const MAX_PACKET_SAMPLES: usize = 5_760;
/// A page holds about this much sound at most before the next begins (a player seeks by
/// pages).
const PAGE_SAMPLES: u64 = RATE as u64;
/// The bytes of a [`Writer`]'s page at most before the next begins (one packet may pass it).
const PAGE_BYTES: usize = 8192;
/// Lacing values a page holds at most.
const MAX_SEGMENTS: usize = 255;
/// A page's header before its lacing values.
const HEAD: usize = 27;

/// Header type flags: a packet going on from the page before, beginning and end of
/// stream. (Written, only an `OpusTags` packet too long for one page goes on to a next: one
/// Opus sound packet always fits a page.)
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

/// The Ogg CRC-32 of `data`, after `crc` of what came before it.
fn crc_on(crc: u32, data: &[u8]) -> u32 {
    data.iter().fold(crc, |crc, b| {
        (crc << 8) ^ CRC_TABLE[((crc >> 24) as u8 ^ b) as usize]
    })
}

/// The Ogg CRC-32 of `page`, over it with its CRC field zero.
fn page_crc(page: &[u8]) -> u32 {
    let crc = crc_on(crc_on(0, &page[..22]), &[0; 4]);
    crc_on(crc, &page[26..])
}

/// An Opus packet's length in samples at 48 kHz, from its TOC byte (RFC 6716 §3.1): the
/// frame length its configuration says times its frame count. `None` for a packet that
/// isn't one (empty, a code 3 packet without its count byte, no frames, more than 120 ms).
pub fn packet_samples(p: &[u8]) -> Option<usize> {
    let toc = *p.first()?;
    let config = toc >> 3;
    let frame = match config {
        // SILK: 10, 20, 40, 60 ms.
        0..=11 => [480, 960, 1_920, 2_880][(config % 4) as usize],
        // Hybrid: 10, 20 ms.
        12..=15 => [480, 960][(config % 2) as usize],
        // CELT: 2.5, 5, 10, 20 ms.
        _ => [120, 240, 480, 960][(config % 4) as usize],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => (*p.get(1)? & 0x3f) as usize,
    };
    let n = frame * frames;
    (n > 0 && n <= MAX_PACKET_SAMPLES).then_some(n)
}

/// Whether an Opus packet is coded in stereo (its TOC byte's `s` bit).
pub fn packet_stereo(p: &[u8]) -> bool {
    p.first().is_some_and(|t| t & 0x04 != 0)
}

/// The `OpusHead` packet (RFC 7845 §5.1): version 1, `channels` (1 or 2), `pre_skip`
/// samples dropped at the start, 48 kHz input, no gain, channel mapping family 0.
fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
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

/// The `OpusTags` packet (RFC 7845 §5.2): `vendor`, and `comments` (each `NAME=value`, such
/// as chapters).
pub fn opus_tags(vendor: &str, comments: &[String]) -> Vec<u8> {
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
fn page(flags: u8, granule: u64, serial: u32, seq: u32, packets: &[&[u8]]) -> Vec<u8> {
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
    let crc = page_crc(&out);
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
    /// A stream with serial number `serial` of `channels` (1 or 2), its first `pre_skip`
    /// samples dropped by a decoder, and its header pages: `vendor` and `comments`
    /// (chapters: any length, the packet over as many pages as it takes) in its `OpusTags`.
    pub fn new(
        serial: u32,
        channels: u8,
        pre_skip: u16,
        vendor: &str,
        comments: &[String],
    ) -> (Writer, Vec<u8>) {
        let mut head = page(FIRST, 0, serial, 0, &[&opus_head(channels, pre_skip)]);
        let pages = header_pages(serial, 1, &opus_tags(vendor, comments), &mut head);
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
        let n = packet_samples(packet).filter(|_| takes(packet))?;
        let segments = packet.len() / 255 + 1;
        let full = self.segments + segments > MAX_SEGMENTS
            || self.bytes + packet.len() > PAGE_BYTES
            || self.samples >= PAGE_SAMPLES;
        let out = (full && !self.waiting.is_empty()).then(|| self.flush(0));
        self.waiting.push(packet.to_vec());
        self.segments += segments;
        self.bytes += packet.len();
        self.samples += n as u64;
        self.granule += n as u64;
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
pub fn takes(packet: &[u8]) -> bool {
    packet_samples(packet).is_some() && packet.len() / 255 < MAX_SEGMENTS
}

/// A whole stream of `channels` (1 or 2) with serial number `serial`: its `OpusHead`
/// (with `pre_skip`) and `OpusTags` (`vendor`) pages, then `packets` (each with its
/// samples at 48 kHz, as [`packet_samples`] reads them) in pages of about a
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
    let head = opus_head(channels, pre_skip);
    let mut out = page(FIRST, 0, serial, 0, &[&head]);
    let tags = opus_tags(vendor, &[]);
    if tags.len() / 255 >= MAX_SEGMENTS {
        return Err(bad("a vendor name too long"));
    }
    out.extend(page(0, 0, serial, 1, &[&tags]));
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
        let packets: Vec<&[u8]> = these.iter().map(|(p, _)| p.as_slice()).collect();
        let (flags, g) = if k == last { (LAST, end) } else { (0, granule) };
        out.extend(page(flags, g, serial, 2 + k as u32, &packets));
    }
    Ok(out)
}

/// An Ogg stream that can't be read (`InvalidData`): why.
pub fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("ogg: {why}"))
}

/// A page as read ([`page_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page<'a> {
    /// Its header type flags.
    pub flags: u8,
    pub granule: u64,
    pub serial: u32,
    pub seq: u32,
    /// Its lacing values, and the bytes they part into packets.
    table: &'a [u8],
    body: &'a [u8],
}

impl Page<'_> {
    /// Its length, header and all: where the next page starts.
    pub fn bytes(&self) -> usize {
        HEAD + self.table.len() + self.body.len()
    }
}

/// The Ogg page at the start of `b`, whole and with its CRC right; `Err`: why there is none
/// (`b` may stop short of its end).
pub fn page_at(b: &[u8]) -> Result<Page<'_>, &'static str> {
    if b.len() < HEAD || &b[..4] != b"OggS" || b[4] != 0 {
        return Err("not an Ogg page");
    }
    let short = "a page cut short";
    let at = HEAD + usize::from(b[26]);
    let table = b.get(HEAD..at).ok_or(short)?;
    let len = at + table.iter().map(|&v| usize::from(v)).sum::<usize>();
    let page = b.get(..len).ok_or(short)?;
    let four = |i: usize| u32::from_le_bytes([page[i], page[i + 1], page[i + 2], page[i + 3]]);
    if page_crc(page) != four(22) {
        return Err("a page's CRC doesn't match");
    }
    Ok(Page {
        flags: page[5],
        granule: u64::from(four(6)) | u64::from(four(10)) << 32,
        serial: four(14),
        seq: four(18),
        table,
        body: &page[at..],
    })
}

/// A stream's pages joined into its packets, one page after another.
#[derive(Debug, Default)]
pub struct Joiner {
    /// A packet the last page went on with.
    part: Vec<u8>,
    serial: Option<u32>,
}

impl Joiner {
    /// The next page's packets, each to `packet` as it ends. Refused: a page of another
    /// stream.
    pub fn take(&mut self, page: &Page<'_>, mut packet: impl FnMut(Vec<u8>)) -> io::Result<()> {
        if *self.serial.get_or_insert(page.serial) != page.serial {
            return Err(invalid("more than one stream"));
        }
        // (A page not flagged as going on with a packet: what the last left is lost.)
        if page.flags & GOES_ON == 0 {
            self.part.clear();
        }
        let mut rest = page.body;
        for &v in page.table {
            let (part, after) = rest.split_at(usize::from(v));
            self.part.extend_from_slice(part);
            rest = after;
            if v < 255 {
                packet(std::mem::take(&mut self.part));
            }
        }
        Ok(())
    }
}

/// Every packet of the stream in `b`, headers and all, each page shown to `each`.
fn joined(mut b: &[u8], mut each: impl FnMut(&Page<'_>)) -> io::Result<Vec<Vec<u8>>> {
    let mut all = Vec::new();
    let mut joiner = Joiner::default();
    while !b.is_empty() {
        let page = page_at(b).map_err(invalid)?;
        joiner.take(&page, |p| all.push(p))?;
        each(&page);
        b = &b[page.bytes()..];
    }
    Ok(all)
}

/// The sound packets of an Ogg Opus stream, in order: its `OpusHead` and `OpusTags`
/// packets checked and left out, a packet carried on to the next page joined. A page
/// that isn't one, cut short or whose CRC doesn't match, a second stream in it, or no
/// Opus headers is `InvalidData`.
pub fn packets(b: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    let mut all = joined(b, |_| {})?;
    if all.len() < 2 || !all[0].starts_with(b"OpusHead") || !all[1].starts_with(b"OpusTags") {
        return Err(invalid("no OpusHead and OpusTags: not Ogg Opus"));
    }
    all.drain(..2);
    Ok(all)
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
pub fn read(b: &[u8]) -> io::Result<Read> {
    let mut serial = 0;
    let mut pages = Vec::new();
    let mut all = joined(b, |p| {
        serial = p.serial;
        pages.push((p.flags, p.granule, p.seq));
    })?;
    if all.len() < 2 || !all[0].starts_with(b"OpusHead") || all[0].len() < 19 {
        return Err(invalid("no OpusHead: not Ogg Opus"));
    }
    if !all[1].starts_with(b"OpusTags") {
        return Err(invalid("no OpusTags: not Ogg Opus"));
    }
    let head = all[0].clone();
    all.drain(..2);
    let (flags, end, _) = *pages.last().unwrap_or(&(0, 0, 0));
    Ok(Read {
        channels: head[9],
        pre_skip: u16::from_le_bytes([head[10], head[11]]),
        serial,
        packets: all,
        end,
        ended: flags & LAST != 0,
        pages,
    })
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

    /// One page read back: its flags, granule, serial, sequence, lacing and body.
    type Page = (u8, u64, u32, u32, Vec<u8>, Vec<u8>);

    /// Each page of a stream, in order.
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

    /// A page made here by hand: its lacing values worked out, its CRC by the spec's
    /// description.
    fn by_hand(flags: u8, granule: u64, serial: u32, seq: u32, packets: &[&[u8]]) -> Vec<u8> {
        let mut table = Vec::new();
        for p in packets {
            let mut left = p.len();
            while left >= 255 {
                table.push(255);
                left -= 255;
            }
            table.push(left as u8);
        }
        let mut b = b"OggS\0".to_vec();
        b.push(flags);
        b.extend(granule.to_le_bytes());
        b.extend(serial.to_le_bytes());
        b.extend(seq.to_le_bytes());
        b.extend([0; 4]);
        b.push(table.len() as u8);
        b.extend(table);
        b.extend(packets.concat());
        let crc = crc_by_hand(&b);
        b[22..26].copy_from_slice(&crc.to_le_bytes());
        b
    }

    #[test]
    fn the_crc_is_the_spec_s() {
        // The check value of this CRC (init 0, no reflection, no final XOR) for "123456789".
        assert_eq!(crc_by_hand(b"123456789"), 0x89a1_897f);
        assert_eq!(crc_on(0, b"123456789"), 0x89a1_897f);
        let all: Vec<u8> = (0..=255u8).collect();
        let cases: [&[u8]; 4] = [b"", b"OggS", &[0xff; 300], &all];
        for data in cases {
            assert_eq!(crc_on(0, data), crc_by_hand(data));
        }
        // A page's CRC is over the page with its CRC field zero.
        let mut p = page(FIRST, 0, 7, 0, &[&opus_head(1, 312)]);
        let stored = u32::from_le_bytes(p[22..26].try_into().unwrap());
        p[22..26].copy_from_slice(&[0; 4]);
        assert_eq!(stored, crc_by_hand(&p));
    }

    #[test]
    fn the_header_pages_are_laid_out_as_rfc_7845_says() {
        let (_, head) = Writer::new(0x1234_5678, 2, 312, "idn-voice", &[]);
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
        let (_, head) = Writer::new(1, 1, 312, "v", &[]);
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
        let (mut w, _) = Writer::new(1, 1, 312, "v", &[]);
        for _ in 0..10 {
            assert!(w.push(&celt(20, 50)).is_none());
        }
        let (flags, granule, _, seq, table, _) = parse(&w.finish());
        assert_eq!((flags, granule, seq), (LAST, 9600, 2));
        assert_eq!(table, vec![50; 10]);
        // 10 ms packets, and a mix: 480 each, then 960 each.
        let (mut w, _) = Writer::new(1, 1, 312, "v", &[]);
        for _ in 0..4 {
            w.push(&celt(10, 30));
        }
        for _ in 0..3 {
            w.push(&celt(20, 30));
        }
        assert_eq!(parse(&w.finish()).1, 4 * 480 + 3 * 960);
        // Past a second a page ends: each page's granule is every packet's so far.
        let (mut w, _) = Writer::new(1, 1, 312, "v", &[]);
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
        let (mut w, _) = Writer::new(1, 1, 312, "v", &[]);
        w.push(&[]);
        w.push(&celt(20, 10));
        assert_eq!(parse(&w.finish()).1, 960);
    }

    #[test]
    fn packets_of_255_and_600_bytes_are_laced() {
        assert_eq!(lacing(255).collect::<Vec<_>>(), [255, 0]);
        assert_eq!(lacing(600).collect::<Vec<_>>(), [255, 255, 90]);
        assert_eq!(lacing(0).collect::<Vec<_>>(), [0]);
        let (mut w, _) = Writer::new(1, 1, 312, "v", &[]);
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
        let (mut w, _) = Writer::new(1, 1, 312, "v", &[]);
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
        let (mut w, head) = Writer::new(1, 1, 312, "v", &[]);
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
        let (w, _) = Writer::new(1, 1, 312, "v", &[]);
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
        let (mut w, head) = Writer::new(5, 1, 312, "v", &comments);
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
        assert_eq!(
            tag_comments(&opus_tags("v", &[])).unwrap(),
            Vec::<String>::new()
        );
        assert!(tag_comments(b"OpusHead").is_none());
    }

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

    /// A stretch made at once, to the byte: its pages end with 255 lacing values, the last
    /// page's granule position is the end asked for.
    #[test]
    fn a_stretchs_bytes_stay_as_they_are() {
        let list: Vec<(Vec<u8>, u32)> = (0..60).map(|i| (vec![i as u8; 1500], 960)).collect();
        let file = stream(2, 4152, 7, "test", &list, 57_100).unwrap();
        let mut head = b"OpusHead\x01\x02".to_vec();
        // (Pre-skip 4152, 48000 Hz, no gain, mapping family 0.)
        head.extend([0x38, 0x10, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        let part = |r: std::ops::Range<usize>| -> Vec<&[u8]> {
            list[r].iter().map(|(p, _)| p.as_slice()).collect()
        };
        let mut want = by_hand(2, 0, 7, 0, &[&head]);
        want.extend(by_hand(0, 0, 7, 1, &[b"OpusTags\x04\0\0\0test\0\0\0\0"]));
        // (Six lacing values each: 42 fit.)
        want.extend(by_hand(0, 42 * 960, 7, 2, &part(0..42)));
        want.extend(by_hand(4, 57_100, 7, 3, &part(42..60)));
        assert_eq!(file, want);
    }

    /// One page at a time: told from what isn't one, or not all there yet; its packets
    /// joined over pages.
    #[test]
    fn pages_are_read_one_at_a_time() {
        let long = vec![5u8; 70_000];
        let mut b = Vec::new();
        assert_eq!(header_pages(3, 0, &long, &mut b), 2);
        let first = page_at(&b).unwrap();
        assert_eq!((first.flags, first.granule, first.seq), (0, u64::MAX, 0));
        assert_eq!(first.bytes(), HEAD + 255 + 255 * 255);
        let second = page_at(&b[first.bytes()..]).unwrap();
        assert_eq!((second.flags, second.serial, second.seq), (GOES_ON, 3, 1));
        for n in [0, 26] {
            assert_eq!(page_at(&b[..n]), Err("not an Ogg page"));
        }
        for n in [27, 300, first.bytes() - 1] {
            assert_eq!(page_at(&b[..n]), Err("a page cut short"));
        }
        let mut got = Vec::new();
        let mut j = Joiner::default();
        j.take(&first, |p| got.push(p)).unwrap();
        assert!(got.is_empty());
        j.take(&second, |p| got.push(p)).unwrap();
        assert_eq!(got, [long]);
        // Another stream's page.
        let other = page(0, 0, 4, 2, &[&[1]]);
        assert!(j.take(&page_at(&other).unwrap(), |_| {}).is_err());
        let mut bent = other;
        bent[28] ^= 1;
        assert_eq!(page_at(&bent), Err("a page's CRC doesn't match"));
    }
}
