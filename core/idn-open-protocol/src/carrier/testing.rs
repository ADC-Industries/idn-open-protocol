//! A slow path, and media too much for it, for the carriers' tests.

use crate::frame::{Frame, kind};
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

/// Whether a datagram is a QUIC v1 Retry (never coalesced, so it is the datagram's first
/// packet; the type bits of a long header are not header-protected, and its fixed bit may be off).
pub(crate) fn is_retry(d: &[u8]) -> bool {
    d.len() >= 5 && d[0] & 0xb0 == 0xb0 && d[1..5] == [0, 0, 0, 1]
}

/// Relays whose clients never finish a handshake: each passes a client's packets to the
/// server at `port` from its own port of `from` until `end`, and drops the answers, as with
/// first packets from a forged address; with `retries` it passes the Retry packets, as a
/// host does that proves its address and then stops. Returns the ports the clients dial.
pub(crate) fn stalling_relays(
    port: u16,
    from: Ipv4Addr,
    retries: bool,
    n: usize,
    end: Instant,
) -> Vec<u16> {
    let mut pairs: Vec<(UdpSocket, UdpSocket, Option<std::net::SocketAddr>)> = (0..n)
        .map(|_| {
            let front = UdpSocket::bind("127.0.0.1:0").unwrap();
            let back = UdpSocket::bind((from, 0)).unwrap();
            back.connect(("127.0.0.1", port)).unwrap();
            front.set_nonblocking(true).unwrap();
            back.set_nonblocking(true).unwrap();
            (front, back, None)
        })
        .collect();
    let ports = pairs
        .iter()
        .map(|(front, ..)| front.local_addr().unwrap().port())
        .collect();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        while Instant::now() < end {
            for (front, back, client) in &mut pairs {
                while let Ok((n, c)) = front.recv_from(&mut buf) {
                    *client = Some(c);
                    let _ = back.send(&buf[..n]);
                }
                while let Ok(n) = back.recv(&mut buf) {
                    if let (true, Some(c)) = (retries && is_retry(&buf[..n]), *client) {
                        let _ = front.send_to(&buf[..n], c);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    ports
}

/// A relay to the server on `port` that passes `bits_per_s` towards it at most, like a
/// slow upload: packets wait their turn, those that would wait over 150 ms are lost.
pub(crate) fn slow_relay_to(port: u16, bits_per_s: u64) -> u16 {
    slow_relay(port, bits_per_s, true)
}

/// As [`slow_relay_to`], slow from the server to the client: for a carrier whose sender is
/// the server.
pub(crate) fn slow_relay_from(port: u16, bits_per_s: u64) -> u16 {
    slow_relay(port, bits_per_s, false)
}

fn slow_relay(port: u16, bits_per_s: u64, slow_to_server: bool) -> u16 {
    slow_relay_holding(port, bits_per_s, slow_to_server, Duration::from_millis(150))
}

/// [`slow_relay_to`] or [`slow_relay_from`] whose queue holds `holds` of packets (a
/// router's deep queue: what waits longer is lost).
pub(crate) fn slow_relay_holding(
    port: u16,
    bits_per_s: u64,
    slow_to_server: bool,
    holds: Duration,
) -> u16 {
    relay(port, slow_to_server, turns(bits_per_s, holds))
}

/// A relay to the server on `port` over a long way with room to spare: what the server sends
/// arrives `later`, all of it.
pub(crate) fn long_relay_from(port: u16, later: Duration) -> u16 {
    relay(port, false, move |_| Some(Instant::now() + later))
}

/// As [`long_relay_from`], over a way that passes `bits_per_s` at most and holds only `holds`
/// of packets before it: those that would wait longer are lost.
pub(crate) fn short_queue_relay_from(
    port: u16,
    bits_per_s: u64,
    holds: Duration,
    later: Duration,
) -> u16 {
    let mut turn = turns(bits_per_s, holds);
    relay(port, false, move |bytes| turn(bytes).map(|at| at + later))
}

/// When a packet of so many bytes is through a path of `bits_per_s`, after those before it;
/// `None` for one that would wait longer than `holds`.
fn turns(bits_per_s: u64, holds: Duration) -> impl FnMut(usize) -> Option<Instant> + Send {
    let mut last = Instant::now();
    move |bytes| {
        let now = Instant::now();
        if last.saturating_duration_since(now) > holds {
            return None;
        }
        last = last.max(now) + Duration::from_micros(bytes as u64 * 8_000_000 / bits_per_s);
        Some(last)
    }
}

/// A relay to the server on `port` that holds the packets of one direction, those to the
/// server or those from it, until the time `turn` gives for one of so many bytes (`None`: it
/// is lost). The other direction passes at once.
fn relay(
    port: u16,
    held_to_server: bool,
    mut turn: impl FnMut(usize) -> Option<Instant> + Send + 'static,
) -> u16 {
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let back = UdpSocket::bind("127.0.0.1:0").unwrap();
    back.connect(("127.0.0.1", port)).unwrap();
    for s in [&front, &back] {
        s.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        crate::quic::room_for_bursts(s);
    }
    let relay_port = front.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut client = None;
        let mut buf = vec![0u8; 65536];
        let mut waiting: std::collections::VecDeque<(Instant, Vec<u8>)> = Default::default();
        let mut queue = |waiting: &mut std::collections::VecDeque<_>, packet: &[u8]| {
            if let Some(at) = turn(packet.len()) {
                waiting.push_back((at, packet.to_vec()));
            }
        };
        loop {
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                client = Some(from);
                if held_to_server {
                    queue(&mut waiting, &buf[..n]);
                } else {
                    let _ = back.send(&buf[..n]);
                }
            }
            while let Ok(n) = back.recv(&mut buf) {
                if !held_to_server {
                    queue(&mut waiting, &buf[..n]);
                } else if let Some(to) = client {
                    let _ = front.send_to(&buf[..n], to);
                }
            }
            while waiting.front().is_some_and(|w| w.0 <= Instant::now()) {
                let packet = waiting.pop_front().unwrap().1;
                if held_to_server {
                    let _ = back.send(&packet);
                } else if let Some(to) = client {
                    let _ = front.send_to(&packet, to);
                }
            }
        }
    });
    relay_port
}

/// Four seconds of media given to `send` (whether a picture, the frame; its answer: taken or
/// skipped): 20 Mbit/s of pictures, 30 of 83 kB a second, and 3 Mbit/s of sound, 50 messages
/// of 7.7 kB a second. No sound may be skipped, all of it is there (`arrived`: whether
/// pictures, how many) within two seconds of its end, and some pictures came.
pub(crate) fn sound_stays_whole(
    mut send: impl FnMut(bool, Vec<u8>) -> bool,
    arrived: impl Fn(bool) -> usize,
) {
    let message = |kind: u16, bytes: usize| {
        Frame {
            kind,
            scrambled: true,
            version: 0,
            ext: vec![1; 20],
            payload: vec![7; bytes],
        }
        .encode()
    };
    let (mut sound, mut sound_refused, mut pictures) = (0, 0, 0);
    let start = Instant::now();
    for i in 0..400u32 {
        if i % 10 == 0 || i % 10 == 3 || i % 10 == 7 {
            pictures += u32::from(send(true, message(kind::VIDEO, 83_000)));
        }
        if i % 2 == 0 {
            if send(false, message(kind::AUDIO, 7_700)) {
                sound += 1;
            } else {
                sound_refused += 1;
            }
        }
        let due = start + Duration::from_millis(10 * (u64::from(i) + 1));
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    assert_eq!(sound_refused, 0, "sound refused ({sound} taken)");
    let end = Instant::now() + Duration::from_secs(2);
    while arrived(false) < sound && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(arrived(false), sound, "sound arrived");
    let came = arrived(true);
    assert!(came >= 10, "{came} pictures arrived of {pictures} taken");
}

/// `secs` seconds of the media of [`sound_stays_whole`] given to `send`: how late each
/// sound message arrived (`arrived`: whether pictures, how many), in order; those that
/// hadn't two seconds after the end are left out.
pub(crate) fn sound_lateness(
    secs: u32,
    mut send: impl FnMut(bool, Vec<u8>) -> bool,
    arrived: impl Fn(bool) -> usize,
) -> Vec<Duration> {
    let message = |kind: u16, bytes: usize| {
        Frame {
            kind,
            scrambled: true,
            version: 0,
            ext: vec![1; 20],
            payload: vec![7; bytes],
        }
        .encode()
    };
    let mut sent: Vec<Instant> = Vec::new();
    let mut late: Vec<Duration> = Vec::new();
    let note = |sent: &[Instant], late: &mut Vec<Duration>| {
        let n = arrived(false).min(sent.len());
        while late.len() < n {
            late.push(sent[late.len()].elapsed());
        }
    };
    let start = Instant::now();
    for i in 0..secs * 100 {
        if i % 10 == 0 || i % 10 == 3 || i % 10 == 7 {
            send(true, message(kind::VIDEO, 83_000));
        }
        if i % 2 == 0 && send(false, message(kind::AUDIO, 7_700)) {
            sent.push(Instant::now());
        }
        let due = start + Duration::from_millis(10 * (u64::from(i) + 1));
        while Instant::now() < due {
            note(&sent, &mut late);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let end = Instant::now() + Duration::from_secs(2);
    while late.len() < sent.len() && Instant::now() < end {
        note(&sent, &mut late);
        std::thread::sleep(Duration::from_millis(2));
    }
    late
}

/// The sound of [`sound_lateness`] is whole and, once the path has settled (after four
/// seconds), no later than the path's queue makes it: half of it within 1.5 s (0.6 s on a
/// quiet machine, with a queue of that length).
pub(crate) fn assert_in_time(carrier: &str, secs: u32, late: &[Duration]) {
    assert_eq!(late.len(), secs as usize * 50, "{carrier}: sound arrived");
    let mut settled: Vec<u128> = late[200..].iter().map(|d| d.as_millis()).collect();
    settled.sort_unstable();
    let median = settled[settled.len() / 2];
    let by_second: Vec<String> = late
        .chunks(50)
        .map(|c| c.iter().max().map_or(0, |d| d.as_millis()).to_string())
        .collect();
    assert!(
        median < 1500,
        "{carrier}: sound {median} ms late (each second's latest: {})",
        by_second.join(" ")
    );
}
