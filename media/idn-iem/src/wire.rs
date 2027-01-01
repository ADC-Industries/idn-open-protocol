//! The IEM flow's packets (spec/extensions/idn-iem.md §I.4): UDP datagrams, integers big
//! endian, each starting with the same 8 bytes:
//!
//! | Bytes | Field |
//! | --- | --- |
//! | 0–1 | magic `IE` |
//! | 2 | version, 3 |
//! | 3 | kind ([`Kind`]) |
//! | 4–7 | flow id: the desk's (random at its start, never 0); a phone's own packets carry the one it knows, or 0 |
//!
//! and ending with a tag of [`TAG`] bytes over all before it ([`Key`]): made with the
//! session's key (its SUBSCRIBE, KEEPALIVE, BYE and REPLY, and the AUDIO sent to it alone)
//! or the flow's (the multicast AUDIO). A phone gets both over the desk's HTTPS API, so
//! no token and no key crosses in these packets, and a packet nobody with the key made is
//! dropped before anything is taken from it. ([`parse`] reads the fields alone: check the
//! tag first, [`Key::holds`].)
//!
//! Everything is bounded: a packet longer or shorter than its fields say is refused
//! ([`parse`] gives `None`), never read past.

use ring::hmac;

/// Starts every packet.
pub const MAGIC: [u8; 2] = *b"IE";
/// The format's version (3: every packet ends with a tag; SUBSCRIBE carries no token).
pub const VERSION: u8 = 3;
/// The common header's size.
pub const HEADER: usize = 8;
/// An AUDIO packet's own header after the common one (bytes 8–27).
pub const AUDIO_HEADER: usize = 20;
/// The tag's size: HMAC-SHA-256 cut to its first 16 bytes. 128 bits can't be guessed
/// however many packets are tried, and cost about 1 % of a full packet; the whole 32 would
/// add nothing a flow this long-lived needs.
pub const TAG: usize = 16;
/// The largest AUDIO packet the desk sends (its UDP payload, the tag included): under
/// every Wi-Fi and VPN path's MTU, so nothing is fragmented.
pub const MAX_AUDIO: usize = 1400;
/// The largest packet either side reads.
pub const MAX_PACKET: usize = MAX_AUDIO;
/// The largest Opus frame (RFC 6716 §3.2.1).
pub const MAX_FRAME: usize = 1275;

/// A key packets are tagged with: a session's, or the flow's. Tagging and checking take no
/// memory and no lock.
#[derive(Clone)]
pub struct Key {
    raw: [u8; 32],
    mac: hmac::Key,
}

impl std::fmt::Debug for Key {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(…)")
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        same(&self.raw, &other.raw)
    }
}

impl Eq for Key {}

/// Whether two secrets of one length are the same, in the same time wherever they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    let differ = a
        .iter()
        .zip(b)
        .fold(0u8, |d, (x, y)| std::hint::black_box(d | (x ^ y)));
    a.len() == b.len() && differ == 0
}

impl Key {
    /// The key of these (random) bytes.
    pub fn new(raw: [u8; 32]) -> Key {
        Key {
            mac: hmac::Key::new(hmac::HMAC_SHA256, &raw),
            raw,
        }
    }

    /// The key as the desk's API writes it: 64 hex digits.
    pub fn from_hex(s: &str) -> Option<Key> {
        let b = s.as_bytes();
        if b.len() != 64 {
            return None;
        }
        let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        let mut raw = [0u8; 32];
        for (o, c) in raw.iter_mut().zip(b.as_chunks::<2>().0) {
            *o = (digit(c[0])? << 4) | digit(c[1])?;
        }
        Some(Key::new(raw))
    }

    /// As [`from_hex`](Self::from_hex) reads it: a secret, for the desk's API alone.
    pub fn to_hex(&self) -> String {
        self.raw.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Writes the tag into packet `b`'s last [`TAG`] bytes (as [`Packet::to_bytes`] leaves
    /// room for it).
    pub fn seal(&self, b: &mut [u8]) {
        if let Some(at) = b.len().checked_sub(TAG) {
            let (body, tag) = b.split_at_mut(at);
            tag.copy_from_slice(&hmac::sign(&self.mac, body).as_ref()[..TAG]);
        }
    }

    /// Whether packet `b` ends with this key's tag over the rest.
    pub fn holds(&self, b: &[u8]) -> bool {
        b.len().checked_sub(TAG).is_some_and(|at| {
            let (body, tag) = b.split_at(at);
            same(&hmac::sign(&self.mac, body).as_ref()[..TAG], tag)
        })
    }
}

/// What a packet is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// Desk → phones (multicast, or unicast to a session): one frame's channels.
    Audio = 1,
    /// Phone → desk: open or renew a session (its key got from the desk's API before).
    Subscribe = 2,
    /// Desk → phone: the answer to a SUBSCRIBE or a KEEPALIVE.
    Reply = 3,
    /// Phone → desk, every [`crate::KEEPALIVE_MS`]: the session is still wanted.
    Keepalive = 4,
    /// Phone → desk: the session ends now. (5 is not used.)
    Bye = 6,
}

impl Kind {
    fn of(b: u8) -> Option<Kind> {
        Some(match b {
            1 => Kind::Audio,
            2 => Kind::Subscribe,
            3 => Kind::Reply,
            4 => Kind::Keepalive,
            6 => Kind::Bye,
            _ => return None,
        })
    }
}

/// AUDIO's flag: `time` is site time (the site's PTP clock, TAI ns since the PTP epoch);
/// else the desk's own monotonic clock (ns, only differences mean anything).
pub const TIME_SITE: u8 = 1;
/// AUDIO's flag: the desk itself was late with this frame (it was short of processor), by more
/// than 10 ms beyond what is usual there, or has not caught up since such a one. What it is late
/// by says nothing of the network.
pub const SENT_LATE: u8 = 2;

/// One channel's frame in an AUDIO packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The desk channel (from 1), as `GET /api/v1/iem` lists it.
    pub id: u16,
    /// Its Opus frame.
    pub data: Vec<u8>,
}

/// An AUDIO packet: one frame's channels, or a part of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audio {
    pub flow: u32,
    /// The version of the channel list and of the desk's part of the latency (`layout` in
    /// `GET /api/v1/iem`): a phone that sees another fetches the description again.
    pub layout: u16,
    /// The frame's number (+1 a frame, wrapping); every part of a frame has the same.
    pub seq: u32,
    /// When the frame's first sample was taken, ns ([`TIME_SITE`]).
    pub time: u64,
    /// The frame's length in samples at 48 kHz (240: 5 ms).
    pub frame_samples: u16,
    /// This packet's place among the frame's packets (from 0), and how many there are.
    pub part: u8,
    pub parts: u8,
    pub flags: u8,
    pub entries: Vec<Entry>,
}

/// SUBSCRIBE's flags.
pub const WANT_UNICAST: u8 = 1;
pub const WANT_MULTICAST: u8 = 2;

/// A phone's session request (and its renewal). Who it is, the desk knows from the request
/// that got the session's key; the tag proves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscribe {
    pub flow: u32,
    /// The phone's own random id for the session (not 0), kept until it ends.
    pub client: u64,
    /// [`WANT_UNICAST`], [`WANT_MULTICAST`].
    pub flags: u8,
    /// Counts the phone's packets under this key (+1 each, from 1): the desk takes none
    /// twice, nor an older one after a newer.
    pub count: u64,
}

/// What a REPLY says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    /// From the network a token is needed.
    TokenNeeded = 1,
    /// The token was refused (forged, expired, another engine's, …).
    TokenRefused = 2,
    /// The desk sends to as many phones as it may already ([`crate`]'s cap).
    Full = 3,
    /// Too many requests: try again in a second.
    Busy = 4,
    /// The token's scope doesn't allow it (a bus token).
    NotAllowed = 5,
    /// Not a request the desk understands.
    Bad = 6,
    /// A KEEPALIVE for a session the desk doesn't have (it restarted, or the
    /// session timed out): subscribe again.
    Unknown = 7,
}

impl Status {
    pub fn of(b: u8) -> Option<Status> {
        Some(match b {
            0 => Status::Ok,
            1 => Status::TokenNeeded,
            2 => Status::TokenRefused,
            3 => Status::Full,
            4 => Status::Busy,
            5 => Status::NotAllowed,
            6 => Status::Bad,
            7 => Status::Unknown,
            _ => return None,
        })
    }
}

/// The desk's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub flow: u32,
    pub client: u64,
    /// Counts the desk's REPLYs under this key (+1 each, from 1): the phone takes none
    /// twice, nor an older one after a newer.
    pub count: u64,
    pub status: Status,
    /// The channel list's version now.
    pub layout: u16,
    pub keepalive_ms: u16,
    pub timeout_ms: u16,
    /// The next frame's number: AUDIO far from it is an old packet sent again.
    pub seq: u32,
    /// Why, in words (at most 255 bytes).
    pub message: String,
}

/// Any packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Audio(Audio),
    Subscribe(Subscribe),
    Reply(Reply),
    /// (`count`: as [`Subscribe::count`].)
    Keepalive {
        flow: u32,
        client: u64,
        count: u64,
    },
    Bye {
        flow: u32,
        client: u64,
        count: u64,
    },
}

fn header(out: &mut Vec<u8>, kind: Kind, flow: u32) {
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(kind as u8);
    out.extend_from_slice(&flow.to_be_bytes());
}

/// A reader that never goes past the end.
struct Rd<'a>(&'a [u8]);

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap_or([0; 4])))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_be_bytes(b.try_into().unwrap_or([0; 8])))
    }
}

impl Packet {
    /// Its bytes with `key`'s tag.
    pub fn sealed(&self, key: &Key) -> Vec<u8> {
        let mut b = self.to_bytes();
        key.seal(&mut b);
        b
    }

    /// Its bytes, the tag's place empty ([`Key::seal`] fills it).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(64);
        match self {
            Packet::Audio(a) => {
                header(&mut o, Kind::Audio, a.flow);
                o.extend_from_slice(&a.layout.to_be_bytes());
                o.extend_from_slice(&a.seq.to_be_bytes());
                o.extend_from_slice(&a.time.to_be_bytes());
                o.extend_from_slice(&a.frame_samples.to_be_bytes());
                o.extend_from_slice(&[a.part, a.parts, a.flags, a.entries.len() as u8]);
                for e in &a.entries {
                    o.extend_from_slice(&e.id.to_be_bytes());
                    o.extend_from_slice(&(e.data.len() as u16).to_be_bytes());
                    o.extend_from_slice(&e.data);
                }
            }
            Packet::Subscribe(s) => {
                header(&mut o, Kind::Subscribe, s.flow);
                o.extend_from_slice(&s.client.to_be_bytes());
                o.extend_from_slice(&s.count.to_be_bytes());
                o.push(s.flags);
            }
            Packet::Reply(r) => {
                header(&mut o, Kind::Reply, r.flow);
                o.extend_from_slice(&r.client.to_be_bytes());
                o.extend_from_slice(&r.count.to_be_bytes());
                o.push(r.status as u8);
                o.extend_from_slice(&r.layout.to_be_bytes());
                o.extend_from_slice(&r.keepalive_ms.to_be_bytes());
                o.extend_from_slice(&r.timeout_ms.to_be_bytes());
                o.extend_from_slice(&r.seq.to_be_bytes());
                let m = cut(&r.message, 255);
                o.push(m.len() as u8);
                o.extend_from_slice(m.as_bytes());
            }
            Packet::Keepalive {
                flow,
                client,
                count,
            } => {
                header(&mut o, Kind::Keepalive, *flow);
                o.extend_from_slice(&client.to_be_bytes());
                o.extend_from_slice(&count.to_be_bytes());
            }
            Packet::Bye {
                flow,
                client,
                count,
            } => {
                header(&mut o, Kind::Bye, *flow);
                o.extend_from_slice(&client.to_be_bytes());
                o.extend_from_slice(&count.to_be_bytes());
            }
        }
        o.extend_from_slice(&[0; TAG]);
        o
    }
}

/// `s` cut to at most `max` bytes, on a character's edge.
fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A packet from its bytes; `None` for anything not exactly one well-formed packet of
/// this version (longer than [`MAX_PACKET`], fields past its end, bytes left over). Its tag
/// is not looked at: [`Key::holds`] first.
pub fn parse(b: &[u8]) -> Option<Packet> {
    if b.len() > MAX_PACKET || b.len() < HEADER + TAG || b[0..2] != MAGIC || b[2] != VERSION {
        return None;
    }
    let b = &b[..b.len() - TAG];
    let kind = Kind::of(b[3])?;
    let mut r = Rd(&b[HEADER..]);
    let flow = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
    let p = match kind {
        Kind::Audio => {
            let layout = r.u16()?;
            let seq = r.u32()?;
            let time = r.u64()?;
            let frame_samples = r.u16()?;
            let (part, parts, flags, count) = (r.u8()?, r.u8()?, r.u8()?, r.u8()?);
            if parts == 0 || part >= parts {
                return None;
            }
            let mut entries = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let id = r.u16()?;
                let len = r.u16()? as usize;
                if len > MAX_FRAME {
                    return None;
                }
                entries.push(Entry {
                    id,
                    data: r.take(len)?.to_vec(),
                });
            }
            Packet::Audio(Audio {
                flow,
                layout,
                seq,
                time,
                frame_samples,
                part,
                parts,
                flags,
                entries,
            })
        }
        Kind::Subscribe => {
            let (client, count) = (r.u64()?, r.u64()?);
            let flags = r.u8()?;
            Packet::Subscribe(Subscribe {
                flow,
                client,
                flags,
                count,
            })
        }
        Kind::Reply => {
            let (client, count) = (r.u64()?, r.u64()?);
            let status = Status::of(r.u8()?)?;
            let (layout, keepalive_ms, timeout_ms) = (r.u16()?, r.u16()?, r.u16()?);
            let seq = r.u32()?;
            let ml = r.u8()? as usize;
            let message = String::from_utf8(r.take(ml)?.to_vec()).ok()?;
            Packet::Reply(Reply {
                flow,
                client,
                count,
                status,
                layout,
                keepalive_ms,
                timeout_ms,
                seq,
                message,
            })
        }
        Kind::Keepalive => Packet::Keepalive {
            flow,
            client: r.u64()?,
            count: r.u64()?,
        },
        Kind::Bye => Packet::Bye {
            flow,
            client: r.u64()?,
            count: r.u64()?,
        },
    };
    // Exactly one packet: bytes left over are refused too.
    r.0.is_empty().then_some(p)
}

/// One frame's channels packed into AUDIO packets of at most [`MAX_AUDIO`] bytes each, in
/// the order given (a frame is never split inside a channel's entry). Each packet stands
/// alone: one lost costs only its channels' frame, which their decoders conceal. Their tags
/// are still to be made ([`Key::seal`], in place).
pub fn pack_frame(
    flow: u32,
    layout: u16,
    seq: u32,
    time: u64,
    flags: u8,
    frame_samples: u16,
    entries: Vec<Entry>,
) -> Vec<Vec<u8>> {
    let mut groups: Vec<Vec<Entry>> = vec![Vec::new()];
    let mut size = HEADER + AUDIO_HEADER + TAG;
    for e in entries {
        let need = 4 + e.data.len();
        let last = groups.last_mut().expect("one group at least");
        if !last.is_empty() && (size + need > MAX_AUDIO || last.len() == 255) {
            groups.push(Vec::new());
            size = HEADER + AUDIO_HEADER + TAG;
        }
        size += need;
        groups.last_mut().expect("one group at least").push(e);
    }
    let parts = groups.len().min(255) as u8;
    groups
        .into_iter()
        .take(255)
        .enumerate()
        .map(|(part, entries)| {
            Packet::Audio(Audio {
                flow,
                layout,
                seq,
                time,
                frame_samples,
                part: part as u8,
                parts,
                flags,
                entries,
            })
            .to_bytes()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_round_trips() {
        let all = [
            Packet::Audio(Audio {
                flow: 7,
                layout: 3,
                seq: u32::MAX,
                time: 123_456_789,
                frame_samples: 240,
                part: 1,
                parts: 2,
                flags: TIME_SITE,
                entries: vec![
                    Entry {
                        id: 1,
                        data: vec![1, 2, 3],
                    },
                    Entry {
                        id: 64,
                        data: vec![],
                    },
                ],
            }),
            Packet::Subscribe(Subscribe {
                flow: 0,
                client: 99,
                flags: WANT_UNICAST,
                count: 1,
            }),
            Packet::Reply(Reply {
                flow: 7,
                client: 99,
                count: 4,
                status: Status::Full,
                layout: 3,
                keepalive_ms: 1000,
                timeout_ms: 5000,
                seq: u32::MAX,
                message: "the desk sends to 32 phones already".into(),
            }),
            Packet::Keepalive {
                flow: 7,
                client: 1,
                count: 2,
            },
            Packet::Bye {
                flow: 7,
                client: 3,
                count: u64::MAX,
            },
        ];
        for p in all {
            let b = p.to_bytes();
            assert_eq!(parse(&b), Some(p.clone()), "{p:?}");
            // Cut short anywhere, or one byte too many: refused.
            for n in 0..b.len() {
                assert_eq!(parse(&b[..n]), None, "{p:?} cut at {n}");
            }
            let mut long = b.clone();
            long.push(0);
            assert_eq!(parse(&long), None);
        }
    }

    /// Every packet's bytes, written out from spec/extensions/idn-iem.md §I.4's tables: a
    /// phone carries its own copy of this library, so an older or newer one must read them.
    #[test]
    fn the_bytes_of_each_packet() {
        #[rustfmt::skip]
        let audio = [
            0x49, 0x45, 3, 1,       // "IE", version 3, AUDIO
            0x01, 0x02, 0x03, 0x04, // the flow
            0x05, 0x06,             // 8: layout
            0x07, 0x08, 0x09, 0x0A, // 10: seq
            0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // 14: time
            0x00, 0xF0,             // 22: 240 samples
            1, 3,                   // 24: part 1 of 3
            1,                      // 26: site time
            2,                      // 27: two entries
            0x01, 0x02, 0x00, 0x03, 0xAA, 0xBB, 0xCC, // channel 258, 3 bytes
            0x00, 0x40, 0x00, 0x00, // channel 64, none
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // the tag's place
        ];
        #[rustfmt::skip]
        let subscribe = [
            0x49, 0x45, 3, 2,
            0x00, 0x00, 0x00, 0x00, // no flow known yet
            0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, // 8: client
            0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, // 16: count
            2,                      // 24: MULTICAST
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        let reply = [
            0x49, 0x45, 3, 3,
            0x01, 0x02, 0x03, 0x04,
            0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, // 8: client
            0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, // 16: count
            3,                      // 24: FULL
            0x05, 0x06,             // 25: layout
            0x03, 0xE8,             // 27: a KEEPALIVE every 1000 ms
            0x13, 0x88,             // 29: 5000 ms without one ends it
            0x07, 0x08, 0x09, 0x0A, // 31: the next frame's seq
            4, b'f', b'u', b'l', b'l', // 35: the message
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        #[rustfmt::skip]
        let short = |kind: u8| {
            [
                0x49, 0x45, 3, kind, 0x01, 0x02, 0x03, 0x04,
                0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, // 8: client
                0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, // 16: count
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ]
        };
        let (flow, client, count) = (0x0102_0304, 0x2122_2324_2526_2728, 0x3132_3334_3536_3738);
        let all: [(&[u8], Packet); 5] = [
            (
                &audio,
                Packet::Audio(Audio {
                    flow,
                    layout: 0x0506,
                    seq: 0x0708_090A,
                    time: 0x1112_1314_1516_1718,
                    frame_samples: 240,
                    part: 1,
                    parts: 3,
                    flags: TIME_SITE,
                    entries: vec![
                        Entry {
                            id: 258,
                            data: vec![0xAA, 0xBB, 0xCC],
                        },
                        Entry {
                            id: 64,
                            data: vec![],
                        },
                    ],
                }),
            ),
            (
                &subscribe,
                Packet::Subscribe(Subscribe {
                    flow: 0,
                    client,
                    flags: WANT_MULTICAST,
                    count,
                }),
            ),
            (
                &reply,
                Packet::Reply(Reply {
                    flow,
                    client,
                    count,
                    status: Status::Full,
                    layout: 0x0506,
                    keepalive_ms: 1000,
                    timeout_ms: 5000,
                    seq: 0x0708_090A,
                    message: "full".into(),
                }),
            ),
            (
                &short(4),
                Packet::Keepalive {
                    flow,
                    client,
                    count,
                },
            ),
            (
                &short(6),
                Packet::Bye {
                    flow,
                    client,
                    count,
                },
            ),
        ];
        for (bytes, packet) in all {
            assert_eq!(packet.to_bytes(), bytes, "{packet:?}");
            assert_eq!(parse(bytes), Some(packet));
        }
        // SUBSCRIBE's flag bits.
        assert_eq!((WANT_UNICAST, WANT_MULTICAST), (0b01, 0b10));
        // A REPLY's status numbers, and none after them.
        for (n, status) in [
            Status::Ok,
            Status::TokenNeeded,
            Status::TokenRefused,
            Status::Full,
            Status::Busy,
            Status::NotAllowed,
            Status::Bad,
            Status::Unknown,
        ]
        .into_iter()
        .enumerate()
        {
            let mut b = reply;
            b[24] = n as u8;
            let Some(Packet::Reply(r)) = parse(&b) else {
                panic!("status {n}")
            };
            assert_eq!(r.status, status);
            assert_eq!(Packet::Reply(r).to_bytes(), b);
        }
        let mut b = reply;
        b[24] = 8;
        assert_eq!(parse(&b), None);
    }

    #[test]
    fn bad_packets_are_refused() {
        let ok = Packet::Bye {
            flow: 1,
            client: 1,
            count: 1,
        }
        .to_bytes();
        let mut b = ok.clone();
        b[0] = b'X';
        assert_eq!(parse(&b), None);
        let mut b = ok.clone();
        // The version before (no tags), or one not made yet.
        b[2] = VERSION - 1;
        assert_eq!(parse(&b), None);
        b[2] = VERSION + 1;
        assert_eq!(parse(&b), None);
        let mut b = ok.clone();
        b[3] = 99;
        assert_eq!(parse(&b), None);
        // Kind 5 (once a talkback frame) is no packet.
        let mut b = ok.clone();
        b[3] = 5;
        assert_eq!(parse(&b), None);
        assert_eq!(parse(&vec![0; MAX_PACKET + 1]), None);
        // An entry claiming more than an Opus frame can be.
        let mut a = Packet::Audio(Audio {
            flow: 1,
            layout: 1,
            seq: 1,
            time: 0,
            frame_samples: 240,
            part: 0,
            parts: 1,
            flags: 0,
            entries: vec![Entry {
                id: 1,
                data: vec![0; 4],
            }],
        })
        .to_bytes();
        let at = HEADER + AUDIO_HEADER + 2;
        a[at..at + 2].copy_from_slice(&2000u16.to_be_bytes());
        assert_eq!(parse(&a), None);
    }

    #[test]
    fn a_frame_is_packed_under_the_mtu() {
        let entries: Vec<Entry> = (1..=40)
            .map(|id| Entry {
                id,
                data: vec![id as u8; 60],
            })
            .collect();
        let packets = pack_frame(5, 2, 10, 0, 0, 240, entries);
        assert_eq!(packets.len(), 2);
        let mut ids = Vec::new();
        for (k, b) in packets.iter().enumerate() {
            assert!(b.len() <= MAX_AUDIO, "{}", b.len());
            let Some(Packet::Audio(a)) = parse(b) else {
                panic!("not audio")
            };
            assert_eq!((a.part as usize, a.parts, a.seq), (k, 2, 10));
            ids.extend(a.entries.iter().map(|e| e.id));
        }
        assert_eq!(ids, (1..=40).collect::<Vec<u16>>());
        // No channels: one empty packet (the phones still see the frame go by).
        assert_eq!(pack_frame(5, 2, 11, 0, 0, 240, Vec::new()).len(), 1);
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    /// A packet holds under the key that tagged it alone, and only as it was: any bit
    /// changed, the tag cut or left out, another key: refused. (Any host could make them.)
    #[test]
    fn only_the_keys_own_packets_hold() {
        let (key, other) = (Key::new([7; 32]), Key::new([8; 32]));
        let p = Packet::Bye {
            flow: 1,
            client: 2,
            count: 3,
        };
        let b = p.sealed(&key);
        assert!(key.holds(&b));
        assert_eq!(parse(&b), Some(p.clone()));
        assert!(!other.holds(&b));
        assert!(!key.holds(&p.to_bytes()), "no tag");
        for bit in 0..b.len() * 8 {
            let mut x = b.clone();
            x[bit / 8] ^= 1 << (bit % 8);
            assert!(!key.holds(&x), "bit {bit}");
        }
        for n in 0..b.len() {
            assert!(!key.holds(&b[..n]), "cut at {n}");
        }
    }

    /// The tag is HMAC-SHA-256's first 16 bytes (RFC 4231's second case, its key padded
    /// with the zeros HMAC itself pads it with).
    #[test]
    fn the_tag_is_a_cut_hmac() {
        let mut raw = [0u8; 32];
        raw[..4].copy_from_slice(b"Jefe");
        let mut b = b"what do ya want for nothing?".to_vec();
        b.extend_from_slice(&[0; TAG]);
        Key::new(raw).seal(&mut b);
        assert_eq!(
            b[b.len() - TAG..],
            [
                0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
                0x75, 0xc7
            ]
        );
    }

    #[test]
    fn keys_in_hex_and_never_in_a_debug_line() {
        let key = Key::new([0xab; 32]);
        assert_eq!(key.to_hex(), "ab".repeat(32));
        assert_eq!(Key::from_hex(&key.to_hex()), Some(key.clone()));
        for bad in [
            "",
            "ab",
            &"zz".repeat(32),
            &"ab".repeat(33),
            &"é".repeat(32),
        ] {
            assert_eq!(Key::from_hex(bad), None, "{bad}");
        }
        assert!(!format!("{key:?}").contains("ab"));
    }
}
