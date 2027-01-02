//! UDP unicast and multicast media packets (spec §6.3, §6.4): 7-byte packet header,
//! 15+1 XOR forward error correction, and message reassembly. Between IDN ends that agreed on
//! it, a message goes out in as few packets as it needs (`udp-short/1`, §E.33).

use crate::frame::{Frame, FrameError, HEADER_LEN, Header, Limits};
use crate::scramble::TABLE_K;
use std::collections::BTreeMap;

pub const HEADER: usize = 7;
pub const FLAG_FIRST: u8 = 0x01;
pub const FLAG_LAST: u8 = 0x02;
pub const FLAG_PROBE: u8 = 0x04;
/// The packet is of the short form (§E.33): bits 4 to 7 of its flags are its place in its
/// group. The form of §6.3.3 never has this bit.
pub const FLAG_SHORT: u8 = 0x08;
/// In the short form: a parity packet, its place the count of data packets before it. (The
/// probe's bit: a probe is 7 bytes, a parity packet never fewer than 18.)
pub const FLAG_PARITY: u8 = 0x04;
/// Data packets per FEC group; the 16th is parity. In the short form, the most a group has.
pub const GROUP_DATA: u64 = 15;
/// Largest UDP packet accepted (header + data), and the largest NDI 6.3 data packet.
pub const MAX_PACKET: usize = 1500;
pub const NDI_DATA_PACKET: usize = 1445;
/// Largest data packet through a tunnel (header included), in the short form: its parity packet,
/// 11 bytes more, fits the smallest MTU tunnels have (1280) with IPv4's or IPv6's headers. (One
/// larger than the tunnel takes is split, and lost with either half.)
pub const TUNNEL_DATA_PACKET: usize = 1200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub seq: u16,
    pub flags: u8,
    pub id: u32,
}

impl PacketHeader {
    pub fn parse(b: &[u8]) -> Option<Self> {
        let h = b.get(..HEADER)?;
        Some(PacketHeader {
            seq: u16::from_le_bytes([h[0], h[1]]),
            flags: h[2],
            id: u32::from_le_bytes(h[3..7].try_into().unwrap()),
        })
    }

    /// The 7 header bytes: sequence (u16 LE), flags, stream id (u32 LE).
    pub fn bytes(&self) -> [u8; HEADER] {
        let mut b = [0u8; HEADER];
        b[..2].copy_from_slice(&self.seq.to_le_bytes());
        b[2] = self.flags;
        b[3..].copy_from_slice(&self.id.to_le_bytes());
        b
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.bytes());
    }
}

/// The 7-byte probe a sender sends before unicast media (§6.3.1).
pub fn probe(id: u32) -> [u8; 7] {
    let mut p = [0u8; 7];
    p[..2].copy_from_slice(&0x8000u16.to_le_bytes());
    p[2] = FLAG_PROBE;
    p[3..].copy_from_slice(&id.to_le_bytes());
    p
}

/// The reply to a probe: each byte XORed with table K (§6.3.1).
pub fn probe_reply(p: &[u8; 7]) -> [u8; 7] {
    let mut r = *p;
    for (b, k) in r.iter_mut().zip(TABLE_K.iter()) {
        *b ^= k;
    }
    r
}

/// Whether a datagram is a probe for one of `ids`.
pub fn is_probe(d: &[u8], ids: &[u32]) -> bool {
    d.len() == HEADER
        && PacketHeader::parse(d)
            .is_some_and(|h| h.seq == 0x8000 && h.flags == FLAG_PROBE && ids.contains(&h.id))
}

/// How a message is cut into packets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// A multiple of 15 data packets, whatever the message's size, a parity packet after each
    /// 15 (§6.3.3): what NDI receivers take.
    #[default]
    Ndi,
    /// As many data packets of at most this many bytes (header included) as the message needs,
    /// a parity packet after each 15 and after the last (§E.33): for receivers that listed
    /// `udp-short/1`.
    Short(usize),
}

impl Form {
    /// The short form for a receiver over `path`.
    pub(crate) fn short_over(path: idn_common::net::Path) -> Form {
        Form::Short(match path {
            idn_common::net::Path::Tunnel => TUNNEL_DATA_PACKET,
            _ => NDI_DATA_PACKET,
        })
    }
}

/// Where a packet belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    /// The extended sequence number of its group's first packet.
    base: u64,
    /// Its place among the group's data packets; a parity packet's comes after them all.
    slot: usize,
    parity: bool,
    /// The group's count of data packets, where this packet tells it.
    size: Option<usize>,
    short: bool,
}

impl Place {
    /// Of the packet numbered `s` (extended) with `flags`. `None`: one that can't be. With
    /// `ndi_only` no packet is of the short form.
    fn of(s: u64, flags: u8, ndi_only: bool) -> Option<Place> {
        let most = GROUP_DATA as usize;
        if ndi_only || flags & FLAG_SHORT == 0 {
            // By the number alone (§6.5).
            let slot = (s % (GROUP_DATA + 1)) as usize;
            return Some(Place {
                base: s - slot as u64,
                slot,
                parity: slot == most,
                size: Some(most),
                short: false,
            });
        }
        let slot = usize::from(flags >> 4);
        let parity = flags & FLAG_PARITY != 0;
        // (A group has 1 to 15 data packets.)
        let impossible = if parity { 0 } else { most };
        if slot == impossible {
            return None;
        }
        // A group ends with its message, or is full.
        let last = flags & FLAG_LAST != 0 || slot + 1 == most;
        Some(Place {
            base: s.checked_sub(slot as u64)?,
            slot,
            parity,
            size: if parity {
                Some(slot)
            } else {
                last.then_some(slot + 1)
            },
            short: true,
        })
    }
}

/// How many of `packets` numbers in a row, from where groups of `size` data packets go out, are
/// data packets'.
fn data_among(packets: u64, size: usize) -> u64 {
    packets - packets.div_ceil(size as u64 + 1)
}

/// Splits one media message into data packets and parity packets, NDI-style (§6.3.3):
/// a multiple of 15 data packets of nearly equal size, each group followed by parity.
/// `seq` is advanced past the packets produced, from the next group boundary (a multiple of 16)
/// where it isn't at one. Each packet is a `Vec` of its own; the sender sends a message without
/// copying it (`Packets`).
pub fn packetize(msg: &[u8], id: u32, seq: &mut u16) -> Vec<Vec<u8>> {
    let mut packets = Packets::default();
    packets.cut(msg, id, seq, Form::Ndi);
    packets.joined(msg)
}

/// Splits one media message into as many data packets of at most `data_packet` bytes (header
/// included) as it needs, all of one size but the last, and a parity packet for every 15 of them
/// or fewer: the short form (§E.33), for receivers that take it. `data_packet` is [`NDI_DATA_PACKET`], and less
/// through a tunnel ([`TUNNEL_DATA_PACKET`]) and for encrypted multicast, whose sealing adds
/// bytes (§E.17.3). `seq` is advanced past the packets.
pub fn packetize_short(msg: &[u8], id: u32, seq: &mut u16, data_packet: usize) -> Vec<Vec<u8>> {
    let mut packets = Packets::default();
    packets.cut(msg, id, seq, Form::Short(data_packet));
    packets.joined(msg)
}

/// One message cut into UDP packets as [`packetize`] or [`packetize_short`] cuts it, without
/// copying the message: a data packet goes out as its 7-byte header followed by its slice of the
/// message (two pieces of one datagram), a parity packet from a buffer of its own. A
/// sender session keeps one and reuses it from message to message, so a frame costs no
/// allocation or copy per packet.
#[derive(Default)]
pub(crate) struct Packets {
    /// Every packet of the last message cut, in send order.
    list: Vec<Packet>,
    /// The parity packets of the last message cut, back to back.
    parity: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Packet {
    /// The header, then `len` bytes of the message from `at`.
    Data {
        head: [u8; HEADER],
        at: usize,
        len: usize,
    },
    /// `len` bytes of `Packets::parity` from `at` (header, XOR body and length sum).
    Parity { at: usize, len: usize },
}

impl Packets {
    /// Cuts `msg` and sends its packets to `to` (see [`send_pieces`](super::send_pieces) for
    /// the batching and the errors). `seq` is advanced past the packets, as by
    /// [`packetize`] and [`packetize_short`].
    pub(crate) fn send_message(
        &mut self,
        sock: &std::net::UdpSocket,
        to: std::net::SocketAddr,
        msg: &[u8],
        id: u32,
        seq: &mut u16,
        form: Form,
    ) -> std::io::Result<()> {
        self.cut(msg, id, seq, form);
        self.send(sock, to, msg)
    }

    /// Cuts `msg` into data packets of nearly equal size, each group of 15 followed by its
    /// parity: in the form of §6.3.3 a multiple of 15 of them, from a `seq` that is a multiple
    /// of 16; in the short form as many as it needs, the last group with fewer than 15 when
    /// they don't fill it, and all of one size but the last, which has what is left. `seq` is advanced past the packets.
    fn cut(&mut self, msg: &[u8], id: u32, seq: &mut u16, form: Form) {
        self.list.clear();
        self.parity.clear();
        let full = GROUP_DATA as usize;
        let n = match form {
            Form::Ndi => {
                // (At one already, unless messages of the other form went before.)
                *seq = seq.wrapping_add(15) & !15;
                msg.len().div_ceil((NDI_DATA_PACKET - HEADER) * full).max(1) * full
            }
            Form::Short(data_packet) => msg.len().div_ceil(data_packet - HEADER).max(1),
        };
        // In the short form all of one size but the last, which has what is left.
        let each = msg.len().div_ceil(n);
        let mut pos = 0;
        for start in (0..n).step_by(full) {
            let size = full.min(n - start);
            let first = self.list.len();
            let mut longest = 0usize;
            let mut flags_xor = 0u8;
            let mut sum = 0u32;
            for i in 0..size {
                let k = start + i;
                let len = match form {
                    // Nearly equal sizes: the first `msg.len() % n` get one extra byte.
                    Form::Ndi => msg.len() / n + usize::from(k < msg.len() % n),
                    Form::Short(_) => each.min(msg.len() - pos),
                };
                let mut flags = match form {
                    Form::Ndi => 0,
                    Form::Short(_) => FLAG_SHORT | ((i as u8) << 4),
                };
                if k == 0 {
                    flags |= FLAG_FIRST;
                }
                if k == n - 1 {
                    flags |= FLAG_LAST;
                }
                let head = PacketHeader {
                    seq: *seq,
                    flags,
                    id,
                }
                .bytes();
                self.list.push(Packet::Data { head, at: pos, len });
                pos += len;
                *seq = seq.wrapping_add(1);
                longest = longest.max(len);
                flags_xor ^= flags;
                sum += len as u32;
            }
            // Parity = own 7-byte header | XOR of the group's whole data packets (headers
            // included), each zero-padded to the longest, M bytes | u32 sum of data
            // lengths (§6.3.3, the same in the short form but for the header's flags).
            let at = self.parity.len();
            let m = HEADER + longest;
            let head = PacketHeader {
                seq: *seq,
                flags: match form {
                    Form::Ndi => flags_xor,
                    Form::Short(_) => FLAG_SHORT | FLAG_PARITY | ((size as u8) << 4),
                },
                id,
            }
            .bytes();
            self.parity.extend_from_slice(&head);
            self.parity.resize(at + HEADER + m, 0);
            let body = &mut self.parity[at + HEADER..];
            for p in &self.list[first..] {
                if let Packet::Data { head, at, len } = *p {
                    xor_into(&mut body[..HEADER], &head);
                    xor_into(&mut body[HEADER..HEADER + len], &msg[at..at + len]);
                }
            }
            self.parity.extend_from_slice(&sum.to_le_bytes());
            self.list.push(Packet::Parity {
                at,
                len: HEADER + m + 4,
            });
            *seq = seq.wrapping_add(1);
        }
        debug_assert_eq!(pos, msg.len());
    }

    /// One packet as the two pieces of its datagram: a data packet's header and its slice
    /// of `msg`, or a whole parity packet and nothing.
    fn pieces<'a>(&'a self, msg: &'a [u8], p: &'a Packet) -> [&'a [u8]; 2] {
        match p {
            Packet::Data { head, at, len } => [&head[..], &msg[*at..*at + *len]],
            Packet::Parity { at, len } => [&self.parity[*at..*at + *len], &msg[..0]],
        }
    }

    /// The packets as whole datagrams, each a `Vec` of its own.
    fn joined(&self, msg: &[u8]) -> Vec<Vec<u8>> {
        self.list
            .iter()
            .map(|p| self.pieces(msg, p).concat())
            .collect()
    }

    /// Sends the packets of the last [`cut`](Self::cut), which was of this same `msg`,
    /// each datagram from its two pieces. Batching and errors as
    /// [`send_pieces`](super::send_pieces).
    fn send(
        &self,
        sock: &std::net::UdpSocket,
        to: std::net::SocketAddr,
        msg: &[u8],
    ) -> std::io::Result<()> {
        super::send_pieces(sock, to, &self.list, |p| self.pieces(msg, p))
    }
}

/// `dst[i] ^= src[i]` over the shorter of the two.
fn xor_into(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d ^= s;
    }
}

#[derive(Default)]
struct Group {
    /// How many data packets it has, once a packet told.
    size: Option<usize>,
    data: [Option<Vec<u8>>; GROUP_DATA as usize],
    parity: Option<Vec<u8>>,
}

impl Group {
    /// Rebuilds the single missing data packet, if exactly one is missing and parity is
    /// present (§6.3.3).
    fn recover(&mut self) -> Option<usize> {
        // Everything checked before anything is allocated or copied: while a packet is
        // missing this runs for every datagram.
        let parity = self.parity.as_ref()?;
        let size = self.size?;
        let mut missing = (0..size).filter(|&i| self.data[i].is_none());
        let (Some(slot), None) = (missing.next(), missing.next()) else {
            return None;
        };
        // Parity layout: header (7) | XOR body (M) | sum (4) (§6.3.3).
        if parity.len() < 2 * HEADER + 4 {
            return None;
        }
        let m = parity.len() - HEADER - 4;
        let sum = u32::from_le_bytes(parity[HEADER + m..].try_into().unwrap()) as u64;
        let mut others = 0u64;
        for p in self.data[..size].iter().flatten() {
            if p.len() > m {
                return None;
            }
            others += (p.len() - HEADER) as u64;
        }
        let len = sum.checked_sub(others)? as usize;
        if HEADER + len > m {
            return None;
        }
        // (Only the bytes kept: the XOR body's first HEADER + len.)
        let mut x = parity[HEADER..2 * HEADER + len].to_vec();
        for p in self.data[..size].iter().flatten() {
            for (a, b) in x.iter_mut().zip(p) {
                *a ^= b;
            }
        }
        self.data[slot] = Some(x);
        Some(slot)
    }
}

/// Statistics of one stream's reassembly.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UdpStats {
    pub packets: u64,
    pub recovered: u64,
    /// Data packets lost. (Where whole groups of the short form are missing nobody knows how
    /// many of their packets were parity: as many as in groups like the one after them.)
    pub lost: u64,
    pub messages: u64,
    /// Messages known to be missing: cut by a loss, or lost from their start (several lost
    /// whole in a row count as one: how many there were isn't known).
    pub dropped_messages: u64,
}

/// Reassembles one stream (one `id`) of UDP media packets into frames.
pub struct UdpReassembler {
    pub id: u32,
    limits: Limits,
    /// Extended sequence number of the next data packet to deliver.
    next: Option<u64>,
    /// The [`JUMP_CONFIRM`] highest distinct sequence numbers taken in, highest first.
    /// Loss is decided on the last of them, so one stray or forged packet far ahead
    /// cannot declare every packet before it lost.
    top: [u64; JUMP_CONFIRM],
    /// The groups with packets not passed yet, by their first packet's number.
    groups: BTreeMap<u64, Group>,
    /// The last packet taken in was of the short form.
    short: bool,
    /// Buffers of the packets done with, for the next ones (at most [`SPARES`]).
    spares: Vec<Vec<u8>>,
    msg: Assembly,
    in_msg: bool,
    /// Between a message given up (counted) and the next one's first packet; so too before
    /// the stream's first message.
    broken: bool,
    /// Packets far from `next` that agree with each other: a sender restart (or a jump
    /// ahead) is believed once there are [`JUMP_CONFIRM`] of them.
    jump: Vec<(u64, Vec<u8>)>,
    pub stats: UdpStats,
    /// Encrypted multicast (§E.17.4): messages are handed on unparsed, with their
    /// trailer, as [`MESSAGE_KIND`](crate::mcast::MESSAGE_KIND) frames of this stream;
    /// the input checks and orders them.
    pub wrap: Option<u8>,
    /// No packet is taken for one of the short form (§E.33), whatever its flags: on plain
    /// multicast, which has none, and from a source that didn't list `udp-short/1`.
    pub ndi_only: bool,
}

/// How many packets past a gap to wait before declaring it lost.
const LOSS_HORIZON: u64 = 64;
/// Reordering tolerated past the end of a group before its losses are final; less past one of
/// few packets ([`UdpReassembler::repair_or_give_up`]).
const REORDER: u64 = 8;
/// A packet further ahead than this resynchronises the stream (bounds memory and work).
const MAX_AHEAD: u64 = 4096;
/// A packet further behind than this means the sender restarted its sequence; real
/// reordering is never this deep.
const MAX_BEHIND: u64 = 256;
/// Packets that must agree on a jump (within [`JUMP_SPREAD`] of each other) before the
/// stream follows it: one late, duplicated or forged packet must not reset it.
const JUMP_CONFIRM: usize = 3;
const JUMP_SPREAD: u64 = 64;
/// The last place a data packet can have in its group.
const LAST_SLOT: usize = GROUP_DATA as usize - 1;
/// Packet buffers kept for reuse: a few groups' worth.
const SPARES: usize = 64;

impl UdpReassembler {
    pub fn new(id: u32, limits: Limits) -> Self {
        UdpReassembler {
            id,
            limits,
            next: None,
            top: [0; JUMP_CONFIRM],
            groups: BTreeMap::new(),
            short: false,
            spares: Vec::new(),
            msg: Assembly::default(),
            in_msg: false,
            broken: true,
            jump: Vec::new(),
            stats: UdpStats::default(),
            wrap: None,
            ndi_only: false,
        }
    }

    /// The message being read can't be completed, or the next one's start is lost: counted
    /// once, however many of its packets are missing.
    fn message_lost(&mut self) {
        self.stats.dropped_messages += u64::from(!self.broken);
        self.broken = true;
        self.in_msg = false;
        self.msg.clear();
    }

    fn unwrap_seq(&self, seq: u16) -> u64 {
        let Some(_) = self.next else {
            return seq as u64 + (1 << 16);
        };
        super::unwrap_seq(self.top[0], seq as u64, 1 << 16)
    }

    /// Feeds one datagram; complete frames are appended to `out`. Packets for other ids
    /// and malformed packets are dropped (§6.5).
    pub fn push(&mut self, d: &[u8], out: &mut Vec<Result<Frame, FrameError>>) {
        let Some(h) = PacketHeader::parse(d) else {
            return;
        };
        // Probes are exactly 7 bytes; in media packets, flag bits other than first/last
        // are ignored (§6.5), but for the short form's. Parity is identified by position only
        // (§6.5), which a packet of the short form says itself.
        if h.id != self.id
            || d.len() > MAX_PACKET
            || (d.len() == HEADER && h.flags & FLAG_PROBE != 0)
        {
            return;
        }
        self.stats.packets += 1;
        let s = self.unwrap_seq(h.seq);
        let Some(place) = Place::of(s, h.flags, self.ndi_only) else {
            return;
        };
        if self.next.is_none() {
            // Start at the beginning of this packet's group.
            self.next = Some(place.base);
            self.top = [0; JUMP_CONFIRM];
            self.top[0] = s;
        }
        let next = self.next.unwrap();
        if s + MAX_BEHIND < next || s > next + MAX_AHEAD {
            // Far behind (the sender restarted its sequence) or far ahead: follow once
            // enough packets agree; until then hold them.
            if self
                .jump
                .first()
                .is_some_and(|(j, _)| s.abs_diff(*j) > JUMP_SPREAD)
            {
                self.jump.clear();
            }
            if !self.jump.iter().any(|(j, _)| *j == s) {
                self.jump.push((s, d.to_vec()));
            }
            if self.jump.len() < JUMP_CONFIRM {
                return;
            }
            let jump = std::mem::take(&mut self.jump);
            let places: Vec<(Place, Vec<u8>)> = jump
                .into_iter()
                .filter_map(|(j, d)| Some((Place::of(j, d[2], self.ndi_only)?, d)))
                .collect();
            let start = places.iter().map(|(p, _)| p.base).min().unwrap_or(s);
            if start > next {
                // Ahead: the skipped data packets are lost.
                let size = places.iter().find_map(|(p, _)| p.size);
                self.stats.lost += data_among(start - next, size.unwrap_or(GROUP_DATA as usize));
            }
            if start > next || self.in_msg {
                self.message_lost();
            }
            // (Where the next message starts isn't known yet.)
            self.broken = true;
            self.groups.clear();
            self.next = Some(start);
            self.top = [0; JUMP_CONFIRM];
            for (p, d) in &places {
                self.insert(*p, d);
            }
            self.drain(out);
            return;
        }
        self.jump.clear();
        if s < next {
            return; // late duplicate
        }
        self.insert(place, d);
        self.drain(out);
    }

    fn insert(&mut self, place: Place, d: &[u8]) {
        let s = place.base + place.slot as u64;
        if !self.top.contains(&s)
            && let Some(i) = self.top.iter().position(|&t| s > t)
        {
            self.top.copy_within(i..JUMP_CONFIRM - 1, i + 1);
            self.top[i] = s;
        }
        // Into the buffer of a packet done with, when there is one: no allocation per
        // packet.
        let mut buf = self.spares.pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(d);
        self.short = place.short;
        let g = self.groups.entry(place.base).or_default();
        g.size = g.size.or(place.size);
        let slot = if place.parity {
            &mut g.parity
        } else {
            &mut g.data[place.slot]
        };
        if let Some(old) = slot.replace(buf) {
            self.spare(old);
        }
    }

    /// Keeps a packet's buffer for a later packet.
    fn spare(&mut self, buf: Vec<u8>) {
        if self.spares.len() < SPARES {
            self.spares.push(buf);
        }
    }

    /// Forgets the groups before the next packet, their packets' buffers kept for the next
    /// ones.
    fn forget_passed(&mut self) {
        let next = self.next.unwrap_or(0);
        while let Some(e) = self.groups.first_entry() {
            if *e.key() + e.get().size.unwrap_or(LAST_SLOT) as u64 >= next {
                return;
            }
            let g = e.remove();
            for p in g.data.into_iter().chain([g.parity]).flatten() {
                self.spare(p);
            }
        }
    }

    /// The group packet `next` belongs to, as its first packet's number and its count of data
    /// packets, as far as they are known: by the group's packets; in the form of §6.3.3 by the
    /// number alone.
    fn group_at(&self, next: u64) -> Option<(u64, Option<usize>)> {
        let (base, g) = match self.groups.range(..=next).next_back() {
            Some((base, g)) if *base + g.size.unwrap_or(LAST_SLOT) as u64 >= next => (*base, g),
            _ if self.short => return None,
            _ => return Some((next - next % 16, Some(GROUP_DATA as usize))),
        };
        Some((base, g.size))
    }

    /// Data packet `next`, of `group`, isn't there: rebuilt if it can be, or given up once
    /// enough came past it. False: waited for.
    fn repair_or_give_up(&mut self, next: u64, group: Option<(u64, Option<usize>)>) -> bool {
        if let Some((base, _)) = group
            && let Some(g) = self.groups.get_mut(&base)
            && g.recover() == Some((next - base) as usize)
        {
            self.stats.recovered += 1;
            return true;
        }
        // Where what is missing ends, and how many data packets a group has there: its own
        // group, or, while nothing tells how long that is, up to the next group there is.
        let (end, size) = match group {
            Some((base, Some(size))) => (Some(base + size as u64 + 1), size),
            _ => match self.groups.range(next + 1..).next() {
                Some((base, g)) => (Some(*base), g.size.unwrap_or(GROUP_DATA as usize)),
                None => (None, GROUP_DATA as usize),
            },
        };
        // (Past a group of few packets fewer are waited for: 8 more packets of sound in small
        // blocks are four blocks, which would all wait behind the lost one.)
        let reorder = REORDER.min(size.saturating_sub(1) as u64);
        // Judged on the JUMP_CONFIRM-th highest packet, not the highest alone: one
        // packet up to MAX_AHEAD ahead made thousands lost.
        let past = self.top[JUMP_CONFIRM - 1];
        if past <= next + LOSS_HORIZON && end.is_none_or(|end| past < end + reorder) {
            return false;
        }
        // Give up on this packet: the current message is lost.
        self.message_lost();
        if let Some((_, Some(_))) = group {
            self.stats.lost += 1;
            self.next = Some(next + 1);
            return true;
        }
        // Everything up to the next group: a message's, or several messages'.
        let end = end.unwrap_or(next + 1);
        let held = group
            .and_then(|(base, _)| self.groups.get(&base)?.data.get((next - base) as usize..))
            .map_or(0, |rest| rest.iter().flatten().count() as u64);
        self.stats.lost += data_among(end - next, size).saturating_sub(held);
        self.next = Some(end);
        self.forget_passed();
        true
    }

    fn drain(&mut self, out: &mut Vec<Result<Frame, FrameError>>) {
        while let Some(next) = self.next {
            let group = self.group_at(next);
            if let Some((base, Some(size))) = group
                && next == base + size as u64
            {
                // The parity packet's place: the group is finished.
                self.next = Some(next + 1);
                self.forget_passed();
                continue;
            }
            // Read in place: the packet stays in its group for FEC of later losses
            // (no copy per packet).
            let packet = group.and_then(|(base, _)| {
                let data = &self.groups.get(&base)?.data;
                data.get((next - base) as usize)?.as_deref()
            });
            let Some(p) = packet else {
                if self.repair_or_give_up(next, group) {
                    continue;
                }
                return;
            };
            self.next = Some(next + 1);
            let flags = p[2];
            if flags & FLAG_FIRST != 0 {
                if self.in_msg {
                    // (The fields by themselves: `p` borrows the groups.)
                    self.stats.dropped_messages += u64::from(!self.broken);
                    self.broken = true;
                }
                self.msg.start(self.wrap);
                self.in_msg = true;
                self.broken = false;
            }
            if !self.in_msg {
                continue;
            }
            if self.msg.len() + p.len() - HEADER > self.limits.max_data_len as usize + 4096 {
                // (The fields by themselves: `p` borrows the groups.)
                self.stats.dropped_messages += u64::from(!self.broken);
                self.broken = true;
                self.in_msg = false;
                self.msg.clear();
                continue;
            }
            self.msg.push(&p[HEADER..]);
            if flags & FLAG_LAST != 0 {
                self.in_msg = false;
                self.stats.messages += 1;
                out.push(self.msg.finish(&self.limits));
            }
        }
    }
}

/// Room made for a payload when its header says so before its bytes are there (a peer
/// could say any length and then not follow); more once a message that long has come.
const TRUSTED_LEN: usize = 1 << 20;

/// One media message put together from the packets (or chunks) it came in. Its header and
/// extension header are kept apart as they arrive, so the payload is written once, straight
/// into the buffer the [`Frame`] then has. (The whole message in one buffer had its payload
/// moved down past the headers.)
#[derive(Default)]
pub(super) struct Assembly {
    /// Bytes of the message so far.
    len: usize,
    /// The header and extension header, up to `need` bytes.
    head: Vec<u8>,
    need: usize,
    header: Option<Header>,
    payload: Vec<u8>,
    /// Handed on unparsed ([`UdpReassembler::wrap`]).
    raw: bool,
    /// The last payload's length: room for the next one.
    last: usize,
}

impl Assembly {
    /// Begins a message; what was there of another is forgotten. With `wrap` it is handed
    /// on unparsed, that byte in front of it.
    pub(super) fn start(&mut self, wrap: Option<u8>) {
        self.clear();
        self.need = HEADER_LEN;
        self.raw = wrap.is_some();
        if let Some(stream) = wrap {
            self.payload.reserve_exact(self.last);
            self.payload.push(stream);
        }
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
        self.head.clear();
        self.header = None;
        self.payload.clear();
    }

    /// Bytes of the message so far.
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// The message's next bytes.
    pub(super) fn push(&mut self, mut d: &[u8]) {
        self.len += d.len();
        while !self.raw && !d.is_empty() && self.head.len() < self.need {
            let (h, rest) = d.split_at((self.need - self.head.len()).min(d.len()));
            self.head.extend_from_slice(h);
            d = rest;
            if self.header.is_none()
                && let Ok(hb) = <&[u8; HEADER_LEN]>::try_from(&self.head[..])
            {
                let h = Header::parse(hb);
                self.need = HEADER_LEN.saturating_add(h.hdr_len as usize);
                self.payload
                    .reserve_exact((h.data_len as usize).min(self.last.max(TRUSTED_LEN)));
                self.header = Some(h);
            }
        }
        self.payload.extend_from_slice(d);
    }

    /// The whole message as a frame.
    pub(super) fn finish(&mut self, limits: &Limits) -> Result<Frame, FrameError> {
        let payload = std::mem::take(&mut self.payload);
        self.last = payload.len();
        if self.raw {
            return Ok(Frame {
                kind: crate::mcast::MESSAGE_KIND,
                scrambled: false,
                version: 0,
                ext: Vec::new(),
                payload,
            });
        }
        let Some(h) = self.header.take() else {
            return Err(FrameError::BadText);
        };
        h.check(limits)?;
        if self.head.len() != self.need || payload.len() != h.data_len as usize {
            return Err(FrameError::BadText);
        }
        Ok(Frame::from_parts(
            h,
            self.head[HEADER_LEN..].to_vec(),
            payload,
        ))
    }
}

/// Parses one reassembled media message: a complete §1.2 frame.
pub fn parse_message(m: &[u8], limits: &Limits) -> Result<Frame, FrameError> {
    match Frame::decode(m, limits)? {
        Some((f, used)) if used == m.len() => Ok(f),
        _ => Err(FrameError::BadText),
    }
}

#[cfg(test)]
mod tests;
