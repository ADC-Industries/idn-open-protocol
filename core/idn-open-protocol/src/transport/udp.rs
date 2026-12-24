//! UDP unicast and multicast media packets (spec §6.3, §6.4): 7-byte packet header,
//! 15+1 XOR forward error correction, and message reassembly.

use crate::frame::{Frame, FrameError, Limits};
use crate::scramble::TABLE_K;
use std::collections::BTreeMap;

pub const HEADER: usize = 7;
pub const FLAG_FIRST: u8 = 0x01;
pub const FLAG_LAST: u8 = 0x02;
pub const FLAG_PROBE: u8 = 0x04;
/// Data packets per FEC group; the 16th is parity.
pub const GROUP_DATA: u64 = 15;
/// Largest UDP packet accepted (header + data), and the largest NDI 6.3 data packet.
pub const MAX_PACKET: usize = 1500;
pub const NDI_DATA_PACKET: usize = 1445;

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

fn is_parity(ext_seq: u64) -> bool {
    ext_seq % (GROUP_DATA + 1) == GROUP_DATA
}

/// Splits one media message into data packets and parity packets, NDI-style (§6.3.3):
/// a multiple of 15 data packets of nearly equal size, each group followed by parity.
/// `seq` is advanced past the packets produced; it must start at a group boundary.
pub fn packetize(msg: &[u8], id: u32, seq: &mut u16) -> Vec<Vec<u8>> {
    packetize_sized(msg, id, seq, NDI_DATA_PACKET)
}

/// [`packetize`] with data packets of at most `data_packet` bytes (header included):
/// smaller for encrypted multicast, whose sealing adds bytes (§E.17.3). Each packet is a
/// `Vec` of its own; the sender sends a message without copying it (`Packets`).
pub fn packetize_sized(msg: &[u8], id: u32, seq: &mut u16, data_packet: usize) -> Vec<Vec<u8>> {
    let mut packets = Packets::default();
    packets.cut(msg, id, seq, data_packet);
    packets.joined(msg)
}

/// One message cut into UDP packets as [`packetize`] cuts it, without copying the message
/// (§6.3.3): a data packet goes out as its 7-byte header followed by its slice of the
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
    /// Cuts `msg` and sends its packets to `to` (see [`send_batch`](super::send_batch) for
    /// the batching and the errors). `seq` is advanced past the packets, as by
    /// [`packetize`].
    pub(crate) fn send_message(
        &mut self,
        sock: &std::net::UdpSocket,
        to: std::net::SocketAddr,
        msg: &[u8],
        id: u32,
        seq: &mut u16,
    ) -> std::io::Result<()> {
        self.cut(msg, id, seq, NDI_DATA_PACKET);
        self.send(sock, to, msg)
    }

    /// Cuts `msg` into a multiple of 15 data packets of at most `data_packet` bytes
    /// (header included) and nearly equal size, each group of 15 followed by its parity
    /// (§6.3.3). `seq` must start at a group boundary; it is advanced past the packets.
    fn cut(&mut self, msg: &[u8], id: u32, seq: &mut u16, data_packet: usize) {
        debug_assert_eq!(*seq as u64 % 16, 0);
        self.list.clear();
        self.parity.clear();
        let max_data = data_packet - HEADER;
        let groups = msg.len().div_ceil(max_data * GROUP_DATA as usize).max(1);
        let n = groups * GROUP_DATA as usize;
        let mut pos = 0;
        for g in 0..groups {
            let first = self.list.len();
            let mut longest = 0usize;
            let mut flags_xor = 0u8;
            let mut sum = 0u32;
            for i in 0..GROUP_DATA as usize {
                let k = g * GROUP_DATA as usize + i;
                // Nearly equal sizes: the first `msg.len() % n` packets get one extra byte.
                let len = msg.len() / n + usize::from(k < msg.len() % n);
                let mut flags = 0;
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
            // Parity = own 7-byte header | XOR of the 15 whole data packets (headers
            // included), each zero-padded to the longest, M bytes | u32 sum of data
            // lengths (§6.3.3).
            let at = self.parity.len();
            let m = HEADER + longest;
            let head = PacketHeader {
                seq: *seq,
                flags: flags_xor,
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

    /// Sends the packets of the last [`cut`](Self::cut), which was of this same `msg`.
    /// On Linux in batches of up to 64 per system call (`sendmmsg`), each datagram from
    /// its two pieces; elsewhere one by one. Errors as [`send_batch`](super::send_batch).
    fn send(
        &self,
        sock: &std::net::UdpSocket,
        to: std::net::SocketAddr,
        msg: &[u8],
    ) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let addr = socket2::SockAddr::from(to);
            let mut first_err = None;
            for chunk in self.list.chunks(64) {
                // Two iovecs a packet, in packet order; not moved once the headers below
                // point into it.
                let mut iov: Vec<libc::iovec> = chunk
                    .iter()
                    .flat_map(|p| self.pieces(msg, p))
                    .map(|s| libc::iovec {
                        iov_base: s.as_ptr() as *mut libc::c_void,
                        iov_len: s.len(),
                    })
                    .collect();
                let mut msgs: Vec<libc::mmsghdr> = iov
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .map(|v| {
                        // SAFETY: a zeroed msghdr is valid; the fields set below point
                        // into `addr` and `iov`, which outlive the call.
                        let mut h: libc::mmsghdr = unsafe { std::mem::zeroed() };
                        h.msg_hdr.msg_name = addr.as_ptr() as *mut libc::c_void;
                        h.msg_hdr.msg_namelen = addr.len();
                        h.msg_hdr.msg_iov = v.as_mut_ptr();
                        h.msg_hdr.msg_iovlen = 2;
                        h
                    })
                    .collect();
                let mut done = 0;
                while done < msgs.len() {
                    // SAFETY: `msgs[done..]` are valid headers (see above); the pieces
                    // they point to (`msg`, `self`) are borrowed for the whole call.
                    let n = unsafe {
                        libc::sendmmsg(
                            sock.as_raw_fd(),
                            msgs[done..].as_mut_ptr(),
                            (msgs.len() - done) as libc::c_uint,
                            0,
                        )
                    };
                    if n < 0 {
                        let e = std::io::Error::last_os_error();
                        if e.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        // This packet is lost (FEC or the next frame covers it): go on.
                        first_err.get_or_insert(e);
                        done += 1;
                    } else {
                        done += n as usize;
                    }
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // No gathering send here: each data packet is put together in one reused
            // buffer (no allocation per packet).
            let mut one = Vec::with_capacity(MAX_PACKET);
            let mut first_err = None;
            for p in &self.list {
                let [a, b] = self.pieces(msg, p);
                let d: &[u8] = if b.is_empty() {
                    a
                } else {
                    one.clear();
                    one.extend_from_slice(a);
                    one.extend_from_slice(b);
                    &one
                };
                if let Err(e) = sock.send_to(d, to) {
                    first_err.get_or_insert(e);
                }
            }
            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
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
        let mut missing = (0..GROUP_DATA as usize).filter(|&i| self.data[i].is_none());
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
        for p in self.data.iter().flatten() {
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
        for p in self.data.iter().flatten() {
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
    groups: BTreeMap<u64, Group>,
    msg: Vec<u8>,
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
}

/// How many packets past a gap to wait before declaring it lost.
const LOSS_HORIZON: u64 = 64;
/// Reordering tolerated past the end of a group before its losses are final.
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

impl UdpReassembler {
    pub fn new(id: u32, limits: Limits) -> Self {
        UdpReassembler {
            id,
            limits,
            next: None,
            top: [0; JUMP_CONFIRM],
            groups: BTreeMap::new(),
            msg: Vec::new(),
            in_msg: false,
            broken: true,
            jump: Vec::new(),
            stats: UdpStats::default(),
            wrap: None,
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
        // are ignored (§6.5). Parity is identified by position only (§6.5).
        if h.id != self.id
            || d.len() > MAX_PACKET
            || (d.len() == HEADER && h.flags & FLAG_PROBE != 0)
        {
            return;
        }
        self.stats.packets += 1;
        let s = self.unwrap_seq(h.seq);
        if self.next.is_none() {
            // Start at the beginning of this packet's group.
            self.next = Some(s - s % 16);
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
            let first = jump.iter().map(|(j, _)| *j).min().unwrap();
            let start = first - first % 16;
            if start > next {
                // Ahead: the skipped data packets are lost.
                self.stats.lost += (start - next) * GROUP_DATA / 16;
            }
            if start > next || self.in_msg {
                self.message_lost();
            }
            // (Where the next message starts isn't known yet.)
            self.broken = true;
            self.groups.clear();
            self.next = Some(start);
            self.top = [0; JUMP_CONFIRM];
            for (j, d) in jump {
                self.insert(j, d);
            }
            self.drain(out);
            return;
        }
        self.jump.clear();
        if s < next {
            return; // late duplicate
        }
        self.insert(s, d.to_vec());
        self.drain(out);
    }

    fn insert(&mut self, s: u64, d: Vec<u8>) {
        if !self.top.contains(&s)
            && let Some(i) = self.top.iter().position(|&t| s > t)
        {
            self.top.copy_within(i..JUMP_CONFIRM - 1, i + 1);
            self.top[i] = s;
        }
        let g = self.groups.entry(s / 16).or_default();
        if is_parity(s) {
            g.parity = Some(d);
        } else {
            g.data[(s % 16) as usize] = Some(d);
        }
    }

    fn drain(&mut self, out: &mut Vec<Result<Frame, FrameError>>) {
        loop {
            let next = self.next.unwrap();
            if is_parity(next) {
                // Group finished: forget it.
                self.groups.remove(&(next / 16));
                self.next = Some(next + 1);
                continue;
            }
            let gi = next / 16;
            let slot = (next % 16) as usize;
            let have = self.groups.get(&gi).is_some_and(|g| g.data[slot].is_some());
            if !have {
                let g = self.groups.entry(gi).or_default();
                if g.recover() == Some(slot) {
                    self.stats.recovered += 1;
                    continue;
                }
                // Judged on the JUMP_CONFIRM-th highest packet, not the highest alone: one
                // packet up to MAX_AHEAD ahead made thousands lost (wide run 2026-12-03).
                let past = self.top[JUMP_CONFIRM - 1];
                if past >= (gi + 1) * 16 + REORDER || past > next + LOSS_HORIZON {
                    // Give up on this packet: the current message is lost.
                    self.stats.lost += 1;
                    self.message_lost();
                    self.next = Some(next + 1);
                    continue;
                }
                return;
            }
            // Read in place: the packet stays in its group for FEC of later losses
            // (no copy per packet).
            let p = self.groups[&gi].data[slot].as_deref().unwrap();
            self.next = Some(next + 1);
            let flags = p[2];
            if flags & FLAG_FIRST != 0 {
                if self.in_msg {
                    // (The fields by themselves: `p` borrows the groups.)
                    self.stats.dropped_messages += u64::from(!self.broken);
                    self.broken = true;
                    self.in_msg = false;
                    self.msg.clear();
                }
                self.msg.clear();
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
            self.msg.extend_from_slice(&p[HEADER..]);
            if flags & FLAG_LAST != 0 {
                self.in_msg = false;
                self.stats.messages += 1;
                out.push(match self.wrap {
                    Some(stream) => {
                        let mut payload = Vec::with_capacity(1 + self.msg.len());
                        payload.push(stream);
                        payload.extend_from_slice(&self.msg);
                        Ok(Frame {
                            kind: crate::mcast::MESSAGE_KIND,
                            scrambled: false,
                            version: 0,
                            ext: Vec::new(),
                            payload,
                        })
                    }
                    // The message's buffer becomes the frame's (no copy).
                    None => parse_owned(std::mem::take(&mut self.msg), &self.limits),
                });
                self.msg.clear();
            }
        }
    }
}

/// [`parse_message`] taking the buffer: the payload stays where it is.
pub fn parse_owned(m: Vec<u8>, limits: &Limits) -> Result<Frame, FrameError> {
    let Some(hb) = m.get(..crate::frame::HEADER_LEN) else {
        return Err(FrameError::BadText);
    };
    let h = crate::frame::Header::parse(hb.try_into().unwrap());
    let n = h.check(limits)?;
    if crate::frame::HEADER_LEN + n != m.len() {
        return Err(FrameError::BadText);
    }
    Ok(Frame::from_buffer(h, m, crate::frame::HEADER_LEN))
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
