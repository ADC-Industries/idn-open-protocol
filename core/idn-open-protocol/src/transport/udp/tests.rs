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
    for data_packet in [NDI_DATA_PACKET, NDI_DATA_PACKET - 61] {
        for start in [0u16, 32, u16::MAX - 47] {
            let (mut a, mut b) = (start, start);
            for &n in &sizes {
                let msg = message(n);
                let mut c = a;
                let want = packetize_reference(&msg, 0x0102_0304, &mut a, data_packet);
                packets.cut(&msg, 0x0102_0304, &mut b, data_packet);
                assert_eq!(packets.joined(&msg), want, "{n} bytes, {data_packet}");
                assert_eq!(a, b, "sequence after {n} bytes");
                assert_eq!(
                    packetize_sized(&msg, 0x0102_0304, &mut c, data_packet),
                    want
                );
                assert_eq!(c, a);
            }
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
        .send_message(&tx, rx.local_addr().unwrap(), &msg, 7, &mut seq)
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
