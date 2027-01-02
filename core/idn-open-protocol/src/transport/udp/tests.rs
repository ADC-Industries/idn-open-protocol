use super::*;
use crate::frame::kind;

fn frame(n: usize, tag: u8) -> Frame {
    Frame {
        kind: kind::VIDEO,
        scrambled: true,
        version: 0,
        ext: vec![tag; 57],
        payload: (0..n).map(|i| i as u8 ^ tag).collect(),
    }
}

#[test]
fn probe_reply_mask() {
    let r = probe_reply(&probe(0x11223344));
    let mask: Vec<u8> = probe(0x11223344)
        .iter()
        .zip(r)
        .map(|(a, b)| a ^ b)
        .collect();
    assert_eq!(idn_common::hex::hex(&mask), "4e4449ae2c20a9");
    assert!(is_probe(&probe(5), &[5]));
    assert!(!is_probe(&probe(5), &[6]));
}

/// The packetiser as it was before [`Packets`] (one `Vec` per packet, the message
/// copied into them): the reference the packets sent are compared with.
fn packetize_reference(msg: &[u8], id: u32, seq: &mut u16, data_packet: usize) -> Vec<Vec<u8>> {
    let max_data = data_packet - HEADER;
    let groups = msg.len().div_ceil(max_data * GROUP_DATA as usize).max(1);
    let n = groups * GROUP_DATA as usize;
    let mut out = Vec::with_capacity(groups * 16);
    let mut pos = 0;
    for g in 0..groups {
        let mut group: Vec<Vec<u8>> = Vec::with_capacity(16);
        for i in 0..GROUP_DATA as usize {
            let k = g * GROUP_DATA as usize + i;
            let len = msg.len() / n + usize::from(k < msg.len() % n);
            let mut flags = 0;
            if k == 0 {
                flags |= FLAG_FIRST;
            }
            if k == n - 1 {
                flags |= FLAG_LAST;
            }
            let mut p = Vec::with_capacity(HEADER + len);
            PacketHeader {
                seq: *seq,
                flags,
                id,
            }
            .write(&mut p);
            p.extend_from_slice(&msg[pos..pos + len]);
            pos += len;
            *seq = seq.wrapping_add(1);
            group.push(p);
        }
        let m = group.iter().map(Vec::len).max().unwrap();
        let flags = group.iter().fold(0, |a, p| a ^ p[2]);
        let mut parity = Vec::with_capacity(HEADER + m + 4);
        PacketHeader {
            seq: *seq,
            flags,
            id,
        }
        .write(&mut parity);
        parity.resize(HEADER + m, 0);
        for p in &group {
            for (x, b) in parity[HEADER..].iter_mut().zip(p) {
                *x ^= b;
            }
        }
        let sum: u32 = group.iter().map(|p| (p.len() - HEADER) as u32).sum();
        parity.extend_from_slice(&sum.to_le_bytes());
        *seq = seq.wrapping_add(1);
        out.extend(group);
        out.push(parity);
    }
    assert_eq!(pos, msg.len());
    out
}

/// A message of `n` bytes that differ (so a slice taken from the wrong place shows).
fn message(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
}

/// The packets cut without copying are byte for byte the reference's, for small,
/// uneven, group-sized and large messages, both packet sizes, and sequence numbers
/// that wrap; the same `Packets` reused from message to message.
#[test]
fn packets_are_byte_for_byte_the_reference() {
    let max = (NDI_DATA_PACKET - HEADER) * GROUP_DATA as usize;
    let sizes = [
        0,
        1,
        14,
        15,
        16,
        259,
        5000,
        max - 1,
        max,
        max + 1,
        3 * max + 17,
        1_078_000,
    ];
    let mut packets = Packets::default();
    for start in [0u16, 32, u16::MAX - 47] {
        let (mut a, mut b) = (start, start);
        for &n in &sizes {
            let msg = message(n);
            let want = packetize_reference(&msg, 0x0102_0304, &mut a, NDI_DATA_PACKET);
            packets.cut(&msg, 0x0102_0304, &mut b, Form::Ndi);
            assert_eq!(packets.joined(&msg), want, "{n} bytes");
            assert_eq!(a, b, "sequence after {n} bytes");
        }
    }
}

/// What reaches the socket (two pieces per data packet on Linux) is the reference's
/// datagrams, in order: 80 packets, more than one `sendmmsg` batch.
#[test]
fn packets_sent_are_the_reference_datagrams() {
    let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let _ = socket2::SockRef::from(&rx).set_recv_buffer_size(4 << 20);
    rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let msg = message(4 * (NDI_DATA_PACKET - HEADER) * GROUP_DATA as usize + 1000);
    let mut seq: u16 = 16;
    let mut reference_seq = seq;
    let want = packetize_reference(&msg, 7, &mut reference_seq, NDI_DATA_PACKET);
    assert_eq!(want.len(), 80);
    let mut packets = Packets::default();
    packets
        .send_message(&tx, rx.local_addr().unwrap(), &msg, 7, &mut seq, Form::Ndi)
        .unwrap();
    let mut buf = [0u8; MAX_PACKET];
    for (i, w) in want.iter().enumerate() {
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], &w[..], "packet {i}");
    }
    assert_eq!(seq, reference_seq);
}

#[test]
fn packetize_matches_observed_shape() {
    let mut seq = 0;
    // A 259-byte message: 15 data + 1 parity (§6.3.3).
    assert_eq!(packetize(&[0; 259], 1, &mut seq).len(), 16);
    // A 1.08 MB message: 750 data + 50 parity.
    let p = packetize(&vec![0; 1_078_000], 1, &mut seq);
    assert_eq!(p.len(), 800);
    // Observed maxima: data 1445 bytes, parity 1456 = 7 + 1445 + 4.
    assert_eq!(
        p.iter()
            .enumerate()
            .filter(|(i, _)| i % 16 != 15)
            .map(|(_, x)| x.len())
            .max(),
        Some(1445)
    );
    assert_eq!(
        p.iter()
            .step_by(16)
            .skip(15)
            .chain(p.iter().skip(15).step_by(16))
            .map(|x| x.len())
            .max(),
        Some(1456)
    );
}

#[test]
fn parity_header_is_xor_of_data_headers() {
    let mut seq = 32;
    let p = packetize(&[7; 5000], 9, &mut seq);
    let mut x = [0u8; HEADER];
    for d in &p[..15] {
        for i in 0..HEADER {
            x[i] ^= d[i];
        }
    }
    // Both the parity packet's own header and the start of its XOR body.
    assert_eq!(&x, &p[15][..HEADER]);
    assert_eq!(&x, &p[15][HEADER..2 * HEADER]);
}

/// Single loss repaired at every position of a group of uneven packets (the short last
/// packet and the first-flagged one included), checked byte for byte.
#[test]
fn repair_every_position_uneven_sizes() {
    let limits = Limits::default();
    let f = frame(15 * 1000 + 7, 3); // uneven split over 15 packets
    let mut seq = 0;
    let pkts = packetize(&f.encode(), 5, &mut seq);
    assert_eq!(pkts.len(), 16);
    for lost in 0..15 {
        let mut r = UdpReassembler::new(5, limits);
        let mut out = Vec::new();
        for (i, p) in pkts.iter().enumerate() {
            if i != lost {
                r.push(p, &mut out);
            }
        }
        // Flush with the next message's packets.
        let mut s2 = seq;
        for p in packetize(&frame(100, 4).encode(), 5, &mut s2) {
            r.push(&p, &mut out);
        }
        assert_eq!(out.remove(0).unwrap(), f, "lost packet {lost}");
        assert_eq!(r.stats.recovered, 1);
    }
}

#[test]
fn reassembly_with_loss_reorder_and_wrap() {
    let limits = Limits::default();
    let frames: Vec<Frame> = (0..30).map(|i| frame(1000 + i * 997, i as u8)).collect();
    let mut seq: u16 = (65_536 - 16 * 20) as u16; // wraps mid-stream
    let mut pkts = Vec::new();
    for f in &frames {
        pkts.extend(packetize(&f.encode(), 77, &mut seq));
    }
    // Drop exactly one data packet in every third group (recoverable), swap neighbours.
    let mut stream: Vec<Vec<u8>> = Vec::new();
    for (i, p) in pkts.iter().enumerate() {
        let in_group = i % 16;
        if (i / 16) % 3 == 0 && in_group == 4 {
            continue;
        }
        stream.push(p.clone());
    }
    for i in (0..stream.len() - 1).step_by(7) {
        stream.swap(i, i + 1);
    }
    let mut r = UdpReassembler::new(77, limits);
    let mut out = Vec::new();
    for p in &stream {
        r.push(p, &mut out);
    }
    let got: Vec<Frame> = out.into_iter().map(Result::unwrap).collect();
    assert_eq!(got, frames);
    assert!(r.stats.recovered > 0);
    assert_eq!(r.stats.lost, 0);
}

#[test]
fn unrecoverable_loss_drops_only_that_message() {
    let limits = Limits::default();
    let frames: Vec<Frame> = (0..5).map(|i| frame(20_000, i)).collect();
    let mut seq = 0;
    let mut pkts = Vec::new();
    for f in &frames {
        pkts.extend(packetize(&f.encode(), 1, &mut seq));
    }
    let per = pkts.len() / 5;
    let mut r = UdpReassembler::new(1, limits);
    let mut out = Vec::new();
    for (i, p) in pkts.iter().enumerate() {
        // Two losses in one group of message 2: not recoverable.
        if i == 2 * per + 3 || i == 2 * per + 5 {
            continue;
        }
        r.push(p, &mut out);
    }
    let got: Vec<Frame> = out.into_iter().filter_map(Result::ok).collect();
    assert_eq!(got.len(), 4);
    assert!(!got.contains(&frames[2]));
    assert_eq!(r.stats.dropped_messages, 1);
}

/// A restarted sender begins again at seq 0; the receiver must follow it.
#[test]
fn sender_restart_resynchronises() {
    let limits = Limits::default();
    let mut r = UdpReassembler::new(9, limits);
    let mut out = Vec::new();
    let mut seq = 0u16;
    for i in 0..30u32 {
        for p in packetize(&frame(3000, i as u8).encode(), 9, &mut seq) {
            r.push(&p, &mut out);
        }
    }
    let before = out.len();
    let mut seq = 0u16; // restart
    for i in 0..5u32 {
        for p in packetize(&frame(3000, 100 + i as u8).encode(), 9, &mut seq) {
            r.push(&p, &mut out);
        }
    }
    assert!(
        out.len() - before >= 4,
        "only {} frames after restart",
        out.len() - before
    );
}

/// One stale packet far behind, or one far ahead, costs nothing.
#[test]
fn a_single_far_packet_does_not_reset_the_stream() {
    let mut r = UdpReassembler::new(9, Limits::default());
    let mut out = Vec::new();
    let mut seq = 0u16;
    let mut pkts = Vec::new();
    for i in 0..200u32 {
        pkts.extend(packetize(&frame(3000, i as u8).encode(), 9, &mut seq));
    }
    assert!(pkts.len() > 600);
    let (old, ahead) = (pkts[3].clone(), {
        let mut s = seq.wrapping_add(10_000);
        packetize(&frame(3000, 0).encode(), 9, &mut s).remove(0)
    });
    for (i, p) in pkts.iter().enumerate() {
        if i == pkts.len() - 100 {
            r.push(&old, &mut out); // a duplicate from long ago (> 256 behind)
        }
        if i == pkts.len() - 93 {
            r.push(&ahead, &mut out);
        }
        r.push(p, &mut out);
    }
    assert_eq!(out.iter().filter(|f| f.is_ok()).count(), 200);
    assert_eq!(r.stats.dropped_messages, 0);
    assert_eq!(r.stats.lost, 0);
}

/// One packet ahead, but within [`MAX_AHEAD`], declares nothing lost: the packets
/// before it still arrive and are delivered. Two of them don't either.
#[test]
fn a_single_packet_within_reach_ahead_loses_nothing() {
    for (gap, strays) in [(70u16, 1), (2000, 1), (4000, 2)] {
        let mut r = UdpReassembler::new(9, Limits::default());
        let mut out = Vec::new();
        let mut seq = 0u16;
        let mut pkts = Vec::new();
        for i in 0..200u32 {
            pkts.extend(packetize(&frame(3000, i as u8).encode(), 9, &mut seq));
        }
        let at = 160; // packet `at` has sequence number `at`
        for (i, p) in pkts.iter().enumerate() {
            if i == at {
                for k in 0..strays {
                    let mut s = (at as u16 + gap + 16 * k) & !15;
                    let stray = packetize(&frame(3000, 0).encode(), 9, &mut s).remove(1);
                    r.push(&stray, &mut out);
                }
            }
            r.push(p, &mut out);
        }
        // (The strays are middle packets: they never complete a message.)
        assert_eq!(out.iter().filter(|f| f.is_ok()).count(), 200, "gap {gap}");
        assert_eq!(r.stats.lost, 0, "gap {gap}");
        assert_eq!(r.stats.dropped_messages, 0, "gap {gap}");
    }
}

/// Real loss is still declared once enough packets arrived past it.
#[test]
fn a_burst_loss_is_given_up_with_three_packets_past_it() {
    let mut r = UdpReassembler::new(9, Limits::default());
    let mut out = Vec::new();
    let mut seq = 0u16;
    let mut pkts = Vec::new();
    for i in 0..20u32 {
        pkts.extend(packetize(&frame(3000, i as u8).encode(), 9, &mut seq));
    }
    // Message 5 (packets 80..96) and the first four of message 6 are lost: 19 data
    // packets, beyond what FEC repairs.
    for p in &pkts[..80] {
        r.push(p, &mut out);
    }
    let before = out.len();
    for p in &pkts[100..] {
        r.push(p, &mut out);
    }
    assert_eq!(out.len() - before, 13, "messages 7 to 19");
    assert_eq!(r.stats.lost, 19);
    assert_eq!(r.stats.dropped_messages, 1, "at least one, no more known");
}

/// A message lost whole, none of its packets seen, counts as lost; a stream joined in the
/// middle of one lost nothing.
#[test]
fn a_message_lost_whole_counts_and_joining_late_does_not() {
    let mut seq = 0u16;
    let msgs: Vec<_> = (0..8)
        .map(|i| packetize(&frame(3000, i).encode(), 9, &mut seq))
        .collect();
    let push = |r: &mut UdpReassembler, p: &[Vec<u8>]| {
        let mut out = Vec::new();
        p.iter().for_each(|p| r.push(p, &mut out));
    };
    let mut r = UdpReassembler::new(9, Limits::default());
    push(&mut r, &msgs[0][5..]);
    for m in &msgs[1..4] {
        push(&mut r, m);
    }
    assert_eq!(r.stats.dropped_messages, 0, "joined in message 0");
    for m in &msgs[5..] {
        push(&mut r, m);
    }
    assert_eq!(r.stats.dropped_messages, 1, "message 4");
}

#[test]
fn garbage_is_harmless() {
    let mut r = UdpReassembler::new(1, Limits::default());
    let mut out = Vec::new();
    let mut seed = 1u64;
    for _ in 0..20_000 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let len = (seed >> 50) as usize % 1500;
        let mut d: Vec<u8> = (0..len).map(|i| (seed >> (i % 56)) as u8).collect();
        if d.len() >= 7 {
            d[3..7].copy_from_slice(&1u32.to_le_bytes());
        }
        r.push(&d, &mut out);
    }
}

/// Whole datagrams and ones in pieces (some empty) leave alike, more than a batch of them.
#[test]
fn datagrams_in_pieces_arrive_joined() {
    let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let _ = socket2::SockRef::from(&rx).set_recv_buffer_size(4 << 20);
    rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let to = rx.local_addr().unwrap();
    let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let packets: Vec<Vec<u8>> = (0..70).map(|i| message(i * 3 + 1)).collect();
    crate::transport::send_batch(&tx, to, &packets).unwrap();
    crate::transport::send_pieces(&tx, to, &packets, |p| {
        let (a, b) = p.split_at(p.len() / 2);
        [a, &p[..0], b]
    })
    .unwrap();
    let mut buf = [0u8; MAX_PACKET];
    for (i, want) in packets.iter().chain(&packets).enumerate() {
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], &want[..], "datagram {i}");
    }
}

/// What a message put together from pieces gives, however it is cut, is what the whole
/// message gives: good ones, and ones cut short, too long, with a wrong length or a header
/// past the limits.
#[test]
fn a_message_in_pieces_is_read_as_the_whole_one() {
    let limits = Limits {
        max_hdr_len: 200,
        max_data_len: 10_000,
    };
    let good = frame(3000, 9).encode();
    let with = |at: usize, v: u32| {
        let mut m = good.clone();
        m[at..at + 4].copy_from_slice(&v.to_le_bytes());
        m
    };
    let messages = [
        good.clone(),
        frame(0, 1).encode(),
        Vec::new(),
        good[..5].to_vec(),
        good[..30].to_vec(),
        good[..good.len() - 1].to_vec(),
        [&good[..], b"x"].concat(),
        with(4, 201),
        with(4, u32::MAX),
        with(8, 10_001),
        with(8, 2999),
        with(4, 58),
    ];
    // One kept from message to message: nothing of the last one stays.
    let mut a = Assembly::default();
    for (i, m) in messages.iter().enumerate() {
        let want = match Frame::decode(m, &limits) {
            Ok(Some((f, used))) if used == m.len() => Ok(f),
            Err(e) => Err(e),
            _ => Err(FrameError::BadText),
        };
        for piece in [1, 7, 12, 69, 1438, 20_000] {
            a.start(None);
            m.chunks(piece).for_each(|p| a.push(p));
            assert_eq!(a.len(), m.len());
            assert_eq!(a.finish(&limits), want, "message {i} in pieces of {piece}");
        }
        // Unparsed: the bytes as they came, the stream's in front.
        a.start(Some(2));
        m.chunks(100).for_each(|p| a.push(p));
        assert_eq!(
            a.finish(&limits).unwrap().payload,
            [&[2u8][..], &m[..]].concat()
        );
    }
}

/// Packet buffers are used again, and a short packet in one that held a long packet brings
/// nothing of it: large and small messages in turn, a packet lost in each and rebuilt.
#[test]
fn packet_buffers_used_again_carry_nothing_over() {
    let mut r = UdpReassembler::new(9, Limits::default());
    let (mut seq, mut out, mut want) = (0u16, Vec::new(), Vec::new());
    for i in 0..40 {
        let f = frame(if i % 2 == 0 { 40_000 } else { 90 }, i);
        for (k, p) in packetize(&f.encode(), 9, &mut seq).iter().enumerate() {
            if k != 3 {
                r.push(p, &mut out);
            }
            assert!(r.spares.len() <= SPARES);
        }
        want.push(f);
    }
    assert!(!r.spares.is_empty());
    let got: Vec<Frame> = out.into_iter().map(Result::unwrap).collect();
    assert_eq!(got, want);
    assert_eq!(r.stats.recovered, 40);
}

/// Most bytes of a message in one packet.
const ROOM: usize = NDI_DATA_PACKET - HEADER;

/// A frame whose message is `n` bytes.
fn frame_of(n: usize, tag: u8) -> Frame {
    let f = frame(n - frame(0, tag).encode().len(), tag);
    assert_eq!(f.encode().len(), n);
    f
}

fn short(f: &Frame, seq: &mut u16) -> Vec<Vec<u8>> {
    packetize_short(&f.encode(), 9, seq, NDI_DATA_PACKET)
}

/// What a receiver makes of `packets`, and its counts.
fn received<'a>(packets: impl IntoIterator<Item = &'a Vec<u8>>) -> (Vec<Frame>, UdpStats) {
    let mut r = UdpReassembler::new(9, Limits::default());
    let mut out = Vec::new();
    packets.into_iter().for_each(|p| r.push(p, &mut out));
    (out.into_iter().map(Result::unwrap).collect(), r.stats)
}

/// A small block of sound is two datagrams, the second in effect a copy of the first: their
/// bytes.
#[test]
fn a_small_message_is_two_datagrams() {
    let (mut seq, f) = (0x0102, frame_of(240, 7));
    let p = short(&f, &mut seq);
    assert_eq!((p.len(), seq), (2, 0x0104));
    let msg = f.encode();
    // First and last, place 0.
    let data = [&[0x02u8, 0x01, 0x0b, 9, 0, 0, 0][..], &msg].concat();
    assert_eq!(p[0], data);
    // Parity after 1 data packet: its XOR is that packet, then the length.
    let parity = [
        &[0x03u8, 0x01, 0x1c, 9, 0, 0, 0][..],
        &data,
        &[240u8, 0, 0, 0],
    ]
    .concat();
    assert_eq!(p[1], parity);
    let (got, stats) = received(&p);
    assert_eq!(got, [f]);
    assert_eq!((stats.packets, stats.messages, stats.lost), (2, 1, 0));
}

/// Through a tunnel no datagram is larger than the smallest MTU tunnels have takes, parity
/// packets and IPv6's headers (40 and 8 bytes) included, and the messages arrive, one packet of
/// each lost. On any other path they are as large as NDI's.
#[test]
fn packets_through_a_tunnel_are_not_split() {
    use idn_common::net::Path;
    let form = Form::short_over(Path::Tunnel);
    for path in [Path::Local, Path::Wired, Path::Wireless, Path::Unknown] {
        assert_eq!(Form::short_over(path), Form::Short(NDI_DATA_PACKET));
    }
    let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = rx.local_addr().unwrap();
    let (mut packets, mut seq, mut buf) = (Packets::default(), 0, [0u8; MAX_PACKET]);
    let room = TUNNEL_DATA_PACKET - HEADER;
    for (n, data) in [
        (240, 1u16),
        (room, 1),
        (room + 1, 2),
        (1400, 2),
        (15 * room, 15),
        (20_000, 17),
        (30 * room, 30),
    ] {
        let (f, first) = (frame_of(n, 3), seq);
        packets
            .send_message(&tx, to, &f.encode(), 9, &mut seq, form)
            .unwrap();
        assert_eq!(seq - first, data + data.div_ceil(15), "{n} bytes");
        let mut came = Vec::new();
        for _ in first..seq {
            let len = rx.recv(&mut buf).unwrap();
            assert!(len + 40 + 8 <= 1280, "{n} bytes: a datagram of {len}");
            came.push(buf[..len].to_vec());
        }
        assert_eq!(received(&came).0, std::slice::from_ref(&f), "{n} bytes");
        assert_eq!(received(&came[1..]).0, [f], "{n} bytes, the first lost");
    }
}

/// Messages of every size around a packet's and a group's bounds: as many packets as they need
/// and no more, each group's places and sizes as they say, and the whole message back.
#[test]
fn short_messages_of_every_size_arrive() {
    // (Bytes, data packets.)
    let sizes = [
        (100, 1usize),
        (ROOM - 1, 1),
        (ROOM, 1),
        (ROOM + 1, 2),
        (2 * ROOM, 2),
        (14 * ROOM + 1, 15),
        (15 * ROOM, 15),
        (15 * ROOM + 1, 16),
        (16 * ROOM, 16),
        (30 * ROOM, 30),
        (30 * ROOM + 1, 31),
        (31 * ROOM, 31),
    ];
    let (mut seq, mut all, mut want) = (5u16, Vec::new(), Vec::new());
    for (k, (bytes, data)) in sizes.into_iter().enumerate() {
        let f = frame_of(bytes, k as u8);
        let first = seq;
        let p = short(&f, &mut seq);
        assert_eq!(p.len(), data + data.div_ceil(15), "{bytes} bytes");
        assert_eq!(seq, first + p.len() as u16);
        assert!(p.iter().all(|p| p.len() <= NDI_DATA_PACKET + 11));
        // All of one size but the last, which is no larger, and not empty.
        let of: Vec<usize> = (p.iter().filter(|p| p[2] & FLAG_PARITY == 0))
            .map(|p| p.len())
            .collect();
        assert!(of[..data - 1].iter().all(|l| *l == of[0]), "{of:?}");
        assert!((HEADER + 1..=of[0]).contains(&of[data - 1]), "{of:?}");
        let parities = p.iter().filter(|p| p[2] & FLAG_PARITY != 0).count();
        assert_eq!(parities, data.div_ceil(15), "{bytes} bytes");
        assert_eq!(
            received(&p).0,
            std::slice::from_ref(&f),
            "{bytes} bytes alone"
        );
        all.extend(p);
        want.push(f);
    }
    let (got, stats) = received(&all);
    assert_eq!(got, want);
    assert_eq!((stats.recovered, stats.lost), (0, 0));
    assert_eq!(stats.packets, all.len() as u64);
}

/// Any one packet of a group lost, its parity included, loses nothing: in groups of one data
/// packet, of some and full ones, and one in every group of a message at once.
#[test]
fn one_loss_in_a_short_group_is_repaired() {
    for bytes in [100, ROOM + 7, 15 * ROOM - 3, 15 * ROOM + 1, 33 * ROOM] {
        let frames: Vec<Frame> = (0..3).map(|i| frame_of(bytes, i)).collect();
        let mut seq = 0;
        let sent: Vec<_> = frames.iter().map(|f| short(f, &mut seq)).collect();
        let parity = |p: &Vec<u8>| p[2] & FLAG_PARITY != 0;
        for lost in 0..sent[1].len() {
            let middle = sent[1].iter().enumerate().filter(|(i, _)| *i != lost);
            let (got, stats) = received(
                (sent[0].iter())
                    .chain(middle.map(|(_, p)| p))
                    .chain(&sent[2]),
            );
            assert_eq!(got, frames, "{bytes} bytes, packet {lost}");
            let repaired = u64::from(!parity(&sent[1][lost]));
            assert_eq!(
                (stats.recovered, stats.lost),
                (repaired, 0),
                "packet {lost}"
            );
            assert_eq!(stats.dropped_messages, 0);
        }
        // The first packet of every group.
        let kept = (sent.iter().flatten()).filter(|p| p[2] >> 4 != 0 || parity(p));
        let (got, stats) = received(kept);
        assert_eq!(got, frames, "{bytes} bytes, each group's first lost");
        assert_eq!((stats.lost, stats.dropped_messages), (0, 0));
    }
}

/// Two losses in a group lose its message, counted once, and no other: whichever two they are,
/// those that leave the group's size unknown too.
#[test]
fn two_losses_in_a_short_group_lose_one_message() {
    for bytes in [100, 2 * ROOM, 5 * ROOM, 15 * ROOM, 17 * ROOM] {
        let frames: Vec<Frame> = (0..8).map(|i| frame_of(bytes, i)).collect();
        let mut seq = 0;
        let sent: Vec<_> = frames.iter().map(|f| short(f, &mut seq)).collect();
        // (The last group of message 3.)
        let all = sent[3].len();
        let start = all - 1 - usize::from(sent[3][all - 1][2] >> 4);
        for a in start..all {
            for b in a + 1..all {
                let mut sent = sent.clone();
                sent[3].remove(b);
                sent[3].remove(a);
                let (got, stats) = received(sent.iter().flatten());
                let want: Vec<&Frame> = (0..8).filter(|i| *i != 3).map(|i| &frames[i]).collect();
                assert_eq!(got.iter().collect::<Vec<_>>(), want, "{bytes}: {a}, {b}");
                assert_eq!(stats.dropped_messages, 1, "{bytes}: {a}, {b}");
                let data = if b == all - 1 { 1 } else { 2 };
                assert_eq!(stats.lost, data, "{bytes}: {a}, {b}");
            }
        }
    }
}

/// Small messages lost whole, several in a row: the next one comes out as soon as three packets
/// came past them, and the count says at least one is gone.
#[test]
fn small_messages_lost_whole_hold_the_next_up_for_three_packets() {
    let mut seq = 0;
    let sent: Vec<_> = (0..20).map(|i| short(&frame(200, i), &mut seq)).collect();
    let mut r = UdpReassembler::new(9, Limits::default());
    let mut out = Vec::new();
    for p in sent[..5].iter().chain(&sent[9..10]).flatten() {
        r.push(p, &mut out);
    }
    assert_eq!(out.len(), 5, "two packets past the gap: waited for");
    r.push(&sent[10][0], &mut out);
    assert_eq!(out.len(), 7, "9 and 10");
    sent[11..]
        .iter()
        .flatten()
        .for_each(|p| r.push(p, &mut out));
    assert_eq!(out.len(), 16);
    assert_eq!((r.stats.lost, r.stats.dropped_messages), (4, 1));
}

/// Packets that overtake others, within a message and from the next one, change nothing.
#[test]
fn short_packets_out_of_order_arrive_in_order() {
    let mut seq = 0;
    let sizes = [
        200,
        200,
        200,
        3000,
        200,
        15 * ROOM,
        200,
        200,
        16 * ROOM,
        200,
    ];
    let frames: Vec<Frame> = (sizes.iter().cycle().take(40).enumerate())
        .map(|(i, n)| frame(*n, i as u8))
        .collect();
    let sent: Vec<Vec<u8>> = (frames.iter()).flat_map(|f| short(f, &mut seq)).collect();
    // (The first packet says where the stream starts.)
    for step in 2..9 {
        let mut p = sent.clone();
        (1..p.len() - 1)
            .step_by(step)
            .for_each(|i| p.swap(i, i + 1));
        let (got, stats) = received(&p);
        assert_eq!(got, frames, "one in {step} swapped");
        assert_eq!((stats.lost, stats.dropped_messages), (0, 0));
    }
    // Small messages swapped whole.
    let mut seq = 0;
    let frames: Vec<Frame> = (0..20).map(|i| frame(200, i)).collect();
    let mut sent: Vec<_> = frames.iter().map(|f| short(f, &mut seq)).collect();
    (1..19).step_by(3).for_each(|i| sent.swap(i, i + 1));
    let (got, stats) = received(sent.iter().flatten());
    assert_eq!(got, frames);
    assert_eq!((stats.lost, stats.dropped_messages), (0, 0));
}

/// Sequence numbers that wrap, anywhere in a group, with one packet in each group lost.
#[test]
fn short_groups_go_on_over_the_sequences_end() {
    let frames: Vec<Frame> = (0..30).map(|i| frame(100 + i * 997, i as u8)).collect();
    for start in 65_400..65_420 {
        let mut seq = start as u16;
        let sent: Vec<_> = frames.iter().flat_map(|f| short(f, &mut seq)).collect();
        assert!(seq < 1000, "wrapped");
        let (got, stats) = received(&sent);
        assert_eq!((got, stats.lost), (frames.clone(), 0), "from {start}");
        let kept = (sent.iter()).filter(|p| p[2] >> 4 != 0 || p[2] & FLAG_PARITY != 0);
        let (got, stats) = received(kept);
        assert_eq!((got, stats.lost), (frames.clone(), 0), "from {start}");
        assert!(stats.recovered >= 30);
    }
}

/// A sender that starts again at 0 is followed, and joining in the middle of a message loses
/// only that one, uncounted.
#[test]
fn a_short_stream_starts_again_and_is_joined_late() {
    let run = |tags: std::ops::Range<u8>| -> Vec<Vec<u8>> {
        let mut seq = 0;
        tags.flat_map(|i| short(&frame(200, i), &mut seq)).collect()
    };
    let (before, after) = (run(0..200), run(200..250));
    let (got, _) = received(before.iter().chain(&after));
    let tags: Vec<u8> = got[200..].iter().map(|f| f.ext[0]).collect();
    assert_eq!(
        tags,
        (200..250).collect::<Vec<u8>>(),
        "the restart lost none"
    );
    let mut seq = 40;
    let sent: Vec<_> = (0..4).map(|i| short(&frame(5000, i), &mut seq)).collect();
    let (got, stats) = received(sent[0][2..].iter().chain(sent[1..].iter().flatten()));
    assert_eq!(got.len(), 3);
    assert_eq!(stats.dropped_messages, 0);
}

/// The two forms can't be taken for each other: no packet of §6.3.3's form has the bit that
/// marks the short one, whose packets all have it, and where only the one form goes the other's
/// bits mean nothing.
#[test]
fn the_forms_are_told_apart() {
    for n in [0, 240, 20_000, 60_000] {
        let msg = message(n);
        assert!(packetize(&msg, 9, &mut 0).iter().all(|p| p[2] < 4));
        let all = packetize_short(&msg, 9, &mut 0, NDI_DATA_PACKET);
        assert!(all.iter().all(|p| p[2] & FLAG_SHORT != 0));
        // None is the length of a probe with the probe's bit.
        assert!((all.iter()).all(|p| p.len() > HEADER || p[2] & FLAG_PROBE == 0));
    }
    // Flags that mean nothing in the form of §6.3.3 are passed over.
    let f = frame(3000, 1);
    let mut p = packetize(&f.encode(), 9, &mut 0);
    p.iter_mut().for_each(|p| p[2] |= 0xf8);
    let mut r = UdpReassembler::new(9, Limits::default());
    r.ndi_only = true;
    let mut out = Vec::new();
    p.iter().for_each(|p| r.push(p, &mut out));
    assert_eq!(out, [Ok(f)]);
}

/// Places that can't be are refused, and short packets of any flags and numbers, in any order,
/// harm nothing.
#[test]
fn impossible_short_packets_are_harmless() {
    assert_eq!(
        Place::of(70_000, FLAG_SHORT | 0xf0, false),
        None,
        "data, 15"
    );
    let parity = FLAG_SHORT | FLAG_PARITY;
    assert_eq!(Place::of(70_000, parity, false), None, "parity of none");
    let mut r = UdpReassembler::new(1, Limits::default());
    let (mut out, mut seed) = (Vec::new(), 1u64);
    for i in 0..50_000u64 {
        seed = (seed.wrapping_mul(6364136223846793005)).wrapping_add(1442695040888963407);
        let near = (i / 3) as u16;
        let seq = near.wrapping_add((seed >> 60) as u16);
        let mut d = vec![0u8; HEADER + (seed >> 40) as usize % 40];
        d[..2].copy_from_slice(&seq.to_le_bytes());
        // (Of the other form now and then.)
        let short = if i % 50 == 0 { 0 } else { FLAG_SHORT };
        d[2] = ((seed >> 48) as u8 & !FLAG_SHORT) | short;
        d[3] = 1;
        r.push(&d, &mut out);
        out.clear();
        assert!(r.groups.len() < 5000);
    }
}
