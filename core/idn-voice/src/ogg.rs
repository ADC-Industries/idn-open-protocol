//! Voice's recordings as Ogg Opus files ([`idn_voice_audio::ogg`], which writes and reads
//! them): the vendor and pre-skip of the streams Voice writes.
//!
//! A recording or an export is written page by page as its packets come ([`writer`]), so a
//! long one is never held whole; a whole stream is made at once by [`encode`] (a recording
//! sent to the site's bucket) and read back into its packets by [`packets`].

use idn_voice_audio::ogg::{RATE, takes};
pub use idn_voice_audio::ogg::{Writer, packet_samples, packet_stereo, packets, tag_comments};

/// The vendor string of the streams Voice writes (`OpusTags`).
pub const VENDOR: &str = "idn-voice";
/// The samples a decoder drops at the start (the encoder's look-ahead, 6.5 ms).
pub const PRE_SKIP: u16 = 312;

/// A stream of Voice's to write: serial number `serial`, `channels` 1 or 2, with `comments`
/// in its `OpusTags` (chapters); and its header pages.
pub fn writer(serial: u32, channels: u8, comments: &[String]) -> (Writer, Vec<u8>) {
    Writer::new(serial, channels, PRE_SKIP, VENDOR, comments)
}

/// A whole Ogg Opus stream of `packets`, as [`Writer`] writes it page by page (serial
/// `serial`, `channels` 1 or 2), and how many packets it holds: those that aren't Opus
/// are left out, as the writer leaves them out.
pub fn encode<'a>(
    serial: u32,
    channels: u8,
    packets: impl IntoIterator<Item = &'a [u8]>,
) -> (Vec<u8>, usize) {
    let (mut w, mut out) = writer(serial, channels, &[]);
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

/// Packets as a recording's frames: each its time from the start (ms), counted from the
/// samples of the packets before it (an Ogg stream keeps no pauses: they play back to
/// back), and the packet.
pub fn timed(packets: Vec<Vec<u8>>) -> Vec<(u32, Vec<u8>)> {
    let mut samples = 0u64;
    packets
        .into_iter()
        .map(|p| {
            let ms = (samples / u64::from(RATE / 1000)).min(u64::from(u32::MAX)) as u32;
            samples += packet_samples(&p).unwrap_or(0) as u64;
            (ms, p)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_voice_audio::ogg::read;
    use std::io;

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
        assert!(read(&file).unwrap().pages.len() > 3);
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

    /// The files Voice writes, to the byte: exports and the bucket's copies are made of them.
    #[test]
    fn the_files_bytes_stay_as_they_are() {
        let head = |channels: u8| {
            let mut h = b"OpusHead\x01".to_vec();
            h.push(channels);
            // (Pre-skip 312, 48000 Hz, no gain, mapping family 0.)
            h.extend([0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
            h
        };
        let no_tags = b"OpusTags\x09\0\0\0idn-voice\0\0\0\0";
        // A page ends with a second of sound (packets 0 to 49), with 8192 bytes (50 and
        // 51), with 255 lacing values (54 to 292); a packet of a multiple of 255 bytes; one
        // that isn't Opus left out.
        let mut list: Vec<Vec<u8>> = (0..50).map(|i| celt(20, 30 + i)).collect();
        list.extend([celt(20, 4000), celt(10, 4000), celt(20, 4000)]);
        list.extend([celt(10, 510), celt(20, 4200)]);
        list.extend((0..260).map(|_| vec![16 << 3, 0]));
        let mut with_junk: Vec<&[u8]> = list.iter().map(Vec::as_slice).collect();
        with_junk.insert(3, &[]);
        let (file, n) = encode(0x0102_0304, 2, with_junk);
        assert_eq!(n, 315);
        let part = |r: std::ops::Range<usize>| -> Vec<&[u8]> {
            list[r].iter().map(Vec::as_slice).collect()
        };
        let mut want = by_hand(2, 0, 0x0102_0304, 0, &[&head(2)]);
        want.extend(by_hand(0, 0, 0x0102_0304, 1, &[no_tags]));
        let pages = [
            (0..50, 48_000),
            (50..52, 49_440),
            (52..54, 50_880),
            // (The long one takes 17 lacing values, each short one another.)
            (54..293, 51_840 + 238 * 120),
        ];
        for (i, (packets, granule)) in pages.into_iter().enumerate() {
            let seq = 2 + i as u32;
            want.extend(by_hand(0, granule, 0x0102_0304, seq, &part(packets)));
        }
        let end = 51_840 + 260 * 120;
        want.extend(by_hand(4, end, 0x0102_0304, 6, &part(293..315)));
        assert_eq!(file, want);

        // Chapters in the tags, over two pages: 255 lacing values, then the rest.
        let comments = ["CHAPTER001=00:00:00.000".to_owned(), "x".repeat(70_000)];
        let (mut w, mut file) = writer(9, 1, &comments);
        assert!(w.push(&celt(20, 3)).is_none());
        file.extend(w.finish());
        let mut tags = b"OpusTags\x09\0\0\0idn-voice\x02\0\0\0\x17\0\0\0".to_vec();
        tags.extend(comments[0].bytes());
        tags.extend(70_000u32.to_le_bytes());
        tags.extend(comments[1].bytes());
        let (first, rest) = tags.split_at(255 * 255);
        let mut want = by_hand(2, 0, 9, 0, &[&head(1)]);
        // (A page the packet goes on from: 255 values of 255, no packet's end.)
        let mut p = b"OggS\0\0".to_vec();
        p.extend([0xFF; 8]);
        p.extend([9, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 255]);
        p.extend([255; 255]);
        p.extend(first);
        let crc = crc_by_hand(&p);
        p[22..26].copy_from_slice(&crc.to_le_bytes());
        want.extend(p);
        want.extend(by_hand(1, 0, 9, 2, &[rest]));
        want.extend(by_hand(4, 960, 9, 3, &[&celt(20, 3)]));
        assert_eq!(file, want);
    }
}
