//! AES67 interoperation (spec/extensions/idn-aes67.md): IDN sound as AES67 streams and
//! AES67 streams as IDN sound. RTP (RFC 3550) carrying L24/L16 PCM (RFC 3190) at 44.1, 48
//! or 96 kHz in 48-frame packets (1 ms at 48 kHz), announced with SAP (RFC 2974) and SDP (RFC 4566, clock lines RFC 7273),
//! timed by the site clock (PTP, idn-clock.md) where this machine follows one.

use idn_common::sync::LockOk as _;
// What a stream is, and how it is announced and found: the protocol library's (a program
// that only looks for streams needs no sound card).
pub use idn_open_protocol::aes67::*;
use idn_open_protocol::api::AudioBlock;
use idn_open_protocol::audio::{Lane, LaneConfig, Mixer};
use idn_open_protocol::ptp::{Ns, UTC_OFFSET_S};
use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---- RTP ----

/// An RTP packet's fields this uses.
#[derive(Debug, PartialEq)]
pub struct Rtp<'a> {
    pub payload_type: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

pub fn rtp_packet(pt: u8, seq: u16, timestamp: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(12 + payload.len());
    p.extend_from_slice(&[0x80, pt & 0x7f]);
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&timestamp.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(payload);
    p
}

/// An RTP sequence number extended past its 16 bits: the value nearest the highest so far
/// (`last`). The first one is numbered from 2^32, so that a packet from just before it (or
/// before a wrap) can't go below zero.
fn extend_seq(last: Option<u64>, seq: u16) -> u64 {
    let Some(last) = last else {
        return (1 << 32) | seq as u64;
    };
    let base = last & !0xffff;
    [base - 0x10000, base, base + 0x10000]
        .map(|b| b | seq as u64)
        .into_iter()
        .min_by_key(|c| c.abs_diff(last))
        .unwrap()
}

pub fn parse_rtp(b: &[u8]) -> Option<Rtp<'_>> {
    if b.len() < 12 || b[0] >> 6 != 2 {
        return None;
    }
    let cc = (b[0] & 0x0f) as usize;
    let mut i = 12 + cc * 4;
    if b[0] & 0x10 != 0 {
        // A header extension: 4 bytes, then its length in words.
        let len = u16::from_be_bytes([*b.get(i + 2)?, *b.get(i + 3)?]) as usize;
        i += 4 + len * 4;
    }
    let mut end = b.len();
    if b[0] & 0x20 != 0 {
        end = end.checked_sub(*b.last()? as usize)?; // padding
    }
    Some(Rtp {
        payload_type: b[1] & 0x7f,
        seq: u16::from_be_bytes([b[2], b[3]]),
        timestamp: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
        ssrc: u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
        payload: b.get(i..end)?,
    })
}

/// Interleaved samples (−1…1) as big-endian PCM (scaled by 2^23 or 2^15, as decoded, so
/// a decoded stream sent again is the same to the bit).
pub fn encode(samples: &[f32], enc: Encoding, out: &mut Vec<u8>) {
    out.clear();
    idn_common::pcm::write(enc.pcm(), true, samples, out);
}

/// Big-endian PCM as interleaved samples.
pub fn decode(b: &[u8], enc: Encoding, out: &mut Vec<f32>) {
    idn_common::pcm::read(enc.pcm(), true, b, out);
}

// ---- The media clock ----

/// Site time now (TAI ns since the PTP epoch): the site clock's when usable (and whether
/// it was), else this machine's clock (UTC + TAI's offset).
fn tai_now() -> (Ns, bool) {
    match idn_open_protocol::node::clock::site_now() {
        Some(t) => (t, true),
        None => {
            let utc = idn_common::epoch::now().as_nanos() as Ns;
            (utc + UTC_OFFSET_S as Ns * 1_000_000_000, false)
        }
    }
}

/// The monotonic time ([`idn_open_protocol::ptp::mono_ns`]) at site time `t`.
fn mono_at(t: Ns) -> i64 {
    let now_mono = idn_open_protocol::ptp::mono_ns();
    match idn_open_protocol::node::clock::usable_mapping() {
        Some(m) => m.mono(t),
        None => now_mono + (t - tai_now().0) as i64,
    }
}

/// A site time as an IDN timestamp (100 ns since 1970, UTC).
fn idn_timestamp(t: Ns) -> i64 {
    ((t - UTC_OFFSET_S as Ns * 1_000_000_000) / 100) as i64
}

mod receive;
mod send;
pub use receive::*;
pub use send::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_numbers_extend_across_wraps_from_any_start() {
        for first in [0u16, 1, 32767, 32768, 40000, 65535] {
            let mut last = None;
            let mut prev = None;
            // Forward through a wrap, then one packet from just before the first.
            for k in 0..70000u32 {
                let seq = first.wrapping_add(k as u16);
                let ext = extend_seq(last, seq);
                if let Some(p) = prev {
                    assert_eq!(ext, p + 1, "start {first}, packet {k}");
                }
                prev = Some(ext);
                last = Some(last.map_or(ext, |l: u64| l.max(ext)));
            }
            let start = extend_seq(None, first);
            assert_eq!(
                extend_seq(Some(start), first.wrapping_sub(1)),
                start - 1,
                "start {first}"
            );
        }
    }

    #[test]
    fn samples_survive_l24_and_l16() {
        let x: Vec<f32> = (0..96).map(|i| ((i as f32) * 0.37).sin() * 0.9).collect();
        for (enc, step) in [
            (Encoding::L24, 0.5 / 8_388_608.0),
            (Encoding::L16, 0.5 / 32_768.0),
        ] {
            let (mut b, mut y) = (Vec::new(), Vec::new());
            encode(&x, enc, &mut b);
            assert_eq!(b.len(), 96 * enc.bytes());
            decode(&b, enc, &mut y);
            assert!(
                x.iter()
                    .zip(&y)
                    .all(|(a, b)| (a - b).abs() <= step as f32 * 1.01),
                "{enc:?}"
            );
            // Decoded and sent again: the same bytes.
            let mut b2 = Vec::new();
            encode(&y, enc, &mut b2);
            assert_eq!(b, b2, "{enc:?}");
        }
        let p = rtp_packet(98, 65535, 0xdead_beef, 7, &[1, 2, 3]);
        assert_eq!(
            parse_rtp(&p),
            Some(Rtp {
                payload_type: 98,
                seq: 65535,
                timestamp: 0xdead_beef,
                ssrc: 7,
                payload: &[1, 2, 3]
            })
        );
    }

    /// An RTP packet's bytes (RFC 3550 §5.1; spec/extensions/idn-aes67.md §A67.3), written
    /// out: version 2, no padding, extension or sources, no marker, payload type 98.
    #[test]
    fn an_rtp_packets_bytes() {
        let p = rtp_packet(98, 0x1234, 0xDEAD_BEEF, 0x0A0B_0C0D, &[1, 2, 3]);
        assert_eq!(
            p,
            [
                0x80, 0x62, // version 2, payload type 98
                0x12, 0x34, // sequence number
                0xDE, 0xAD, 0xBE, 0xEF, // timestamp
                0x0A, 0x0B, 0x0C, 0x0D, // SSRC
                1, 2, 3,
            ]
        );
    }

    /// What another maker's packet may carry besides: contributing sources, a header
    /// extension, padding and the marker (RFC 3550 §5.1, §5.3.1), all passed over.
    #[test]
    fn another_makers_rtp_packet_is_read() {
        #[rustfmt::skip]
        let p = [
            0xB2, 0xE1,             // version 2, padding, extension, 2 sources; marker, 97
            0x00, 0x05,
            0x00, 0x00, 0x01, 0x00,
            0x00, 0x00, 0x00, 0x07,
            0xC1, 0xC1, 0xC1, 0xC1, // the sources
            0xC2, 0xC2, 0xC2, 0xC2,
            0xBE, 0xDE, 0x00, 0x01, // the extension: one word
            0xE1, 0xE1, 0xE1, 0xE1,
            0x40, 0x00, 0x00, 0xC0, 0x00, 0x00, // the sound
            0x00, 0x00, 0x03,       // padding, its length last
        ];
        let r = parse_rtp(&p).unwrap();
        assert_eq!(
            r,
            Rtp {
                payload_type: 97,
                seq: 5,
                timestamp: 256,
                ssrc: 7,
                payload: &[0x40, 0x00, 0x00, 0xC0, 0x00, 0x00],
            }
        );
        // Another version, a header cut short, an extension or padding past its end.
        let with = |at: usize, v: u8| {
            let mut b = p;
            b[at] = v;
            b
        };
        assert_eq!(parse_rtp(&with(0, 0x72)), None);
        assert_eq!(parse_rtp(&p[..11]), None);
        assert_eq!(parse_rtp(&with(23, 0x40)), None);
        assert_eq!(parse_rtp(&with(p.len() - 1, 0xFF)), None);
    }

    /// Samples on the wire: two's complement, most significant byte first (§A67.3:
    /// big-endian L24, RFC 3190; L16), held to full scale.
    #[test]
    fn samples_as_big_endian_bytes() {
        let lsb = 1.0 / 8_388_608.0;
        let x = [0.5, -0.5, 0.25 + lsb, 1.0, -1.0, 0.0];
        let mut b = Vec::new();
        encode(&x, Encoding::L24, &mut b);
        assert_eq!(
            b,
            [
                0x40, 0, 0, 0xC0, 0, 0, 0x20, 0, 0x01, 0x7F, 0xFF, 0xFF, 0x80, 0, 0, 0, 0, 0,
            ]
        );
        encode(
            &[0.5, -0.5, 1.0 / 32_768.0, 1.0, -1.0],
            Encoding::L16,
            &mut b,
        );
        assert_eq!(b, [0x40, 0, 0xC0, 0, 0, 0x01, 0x7F, 0xFF, 0x80, 0]);
        let mut y = Vec::new();
        decode(&[0x40, 0, 0, 0xFF, 0xFF, 0xFF], Encoding::L24, &mut y);
        assert_eq!(y, [0.5, -lsb]);
        y.clear();
        decode(&[0x40, 0, 0xFF, 0xFF], Encoding::L16, &mut y);
        assert_eq!(y, [0.5, -1.0 / 32_768.0]);
    }

    /// SAP packets byte by byte (RFC 2974 §3; §A67.4): announced and withdrawn as sent
    /// here, and what others may send: an IPv6 origin, authentication data, no payload
    /// type; encrypted or compressed ones and another version are left alone.
    #[test]
    fn sap_packets_bytes() {
        let sdp = "v=0\r\n";
        let origin = Ipv4Addr::new(10, 1, 2, 3);
        let head = |flags: u8, auth: u8| vec![flags, auth, 0xAB, 0xCD];
        let four = [10, 1, 2, 3];
        let kind = b"application/sdp\0";
        let join = |parts: &[&[u8]]| parts.concat();
        let sent = join(&[&head(0x20, 0), &four, kind, sdp.as_bytes()]);
        let gone = join(&[&head(0x24, 0), &four, kind, sdp.as_bytes()]);
        assert_eq!(sap_packet(origin, 0xABCD, sdp, false), sent);
        assert_eq!(sap_packet(origin, 0xABCD, sdp, true), gone);
        let v4 = std::net::IpAddr::V4(origin);
        let read = |delete| Some((delete, 0xABCD, v4, sdp.to_owned()));
        assert_eq!(parse_sap(&sent), read(false));
        assert_eq!(parse_sap(&gone), read(true));
        // Two words of authentication data after the origin; and no payload type.
        let auth = join(&[&head(0x20, 2), &four, &[0xEE; 8], kind, sdp.as_bytes()]);
        assert_eq!(parse_sap(&auth), read(false));
        let bare = join(&[&head(0x20, 0), &four, sdp.as_bytes()]);
        assert_eq!(parse_sap(&bare), read(false));
        // An IPv6 origin: 16 bytes of it.
        let v6 = std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 9);
        let six = join(&[&head(0x30, 0), &v6.octets(), kind, sdp.as_bytes()]);
        let want = Some((false, 0xABCD, std::net::IpAddr::V6(v6), sdp.to_owned()));
        assert_eq!(parse_sap(&six), want);
        for flags in [0x22, 0x21, 0x00, 0x40] {
            let other = join(&[&head(flags, 0), &four, kind, sdp.as_bytes()]);
            assert_eq!(parse_sap(&other), None, "{flags:#x}");
        }
        for n in 0..8 {
            assert_eq!(parse_sap(&sent[..n]), None, "cut at {n}");
        }
    }

    #[test]
    fn groups_stay_in_239_69() {
        for n in ["a", "Stage", "IDN program", ""] {
            let g = group_for(n);
            assert!(
                g.octets()[0] == 239
                    && g.octets()[1] == 69
                    && g.octets()[2] > 0
                    && (1..255).contains(&g.octets()[3]),
                "{g}"
            );
        }
    }
}
