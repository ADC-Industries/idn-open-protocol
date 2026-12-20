//! Changing another device's subscriptions (roadmap R.32 stage 1b; spec
//! extensions/idn-aoip-control.md §6.1): the requests, their name checks, and the
//! check of their replies. Pure functions on datagrams; nothing sends them yet (each is
//! switched on once checked on real equipment in the lab, idn-aoip-controller.md K.5).
//!
//! Which request (§6.1): a modern-protocol device (0x2809, 0x280C, 0x280F) takes
//! subscription pages (0x3410) in its own protocol, one media type a page; any other takes
//! clears one channel each (0x3014) and sets in batches of up to 16 (0x3010), both on
//! 0x27FF. Clears go first.
//!
//! Copyright ADC Industries. MIT OR Apache-2.0 (part of idn-aoip-device; written from
//! the clean-room spec idn-aoip-control.md).

use crate::inventory::{self as inv, Malformed};

pub mod op {
    pub const ADD: u16 = 0x3010;
    pub const REMOVE: u16 = 0x3014;
    pub const PAGE: u16 = 0x3410;
}

/// Records in one legacy batch, and in one modern page at most (§6.1).
pub const BATCH: usize = 16;
pub const PAGE_MOST: usize = 32;

/// Media types of a modern page's records (§6.1.3).
pub const AUDIO: u16 = 3;
pub const VIDEO: u16 = 4;

/// One receive channel to take `channel` of the transmitting `device`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sub<'a> {
    pub rx: u16,
    pub channel: &'a str,
    pub device: &'a str,
}

/// A transmit channel's name as a subscription may carry it (§6.1): 1–31 characters,
/// printable ASCII or space.
pub fn channel_name_ok(n: &str) -> bool {
    (1..=31).contains(&n.len()) && n.bytes().all(|b| (0x20..0x7F).contains(&b))
}

/// A transmitting device's name (§6.1): 1–31 letters, digits and `-`, not starting or
/// ending with `-`; or `.`, this device itself (not on protocol 0x2809).
pub fn device_name_ok(n: &str, protocol: u16) -> bool {
    if n == "." {
        return protocol != 0x2809;
    }
    (1..=31).contains(&n.len())
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !n.starts_with('-')
        && !n.ends_with('-')
}

fn check(subs: &[Sub], protocol: u16, most: usize) -> Result<(), String> {
    if subs.is_empty() || subs.len() > most {
        return Err(format!(
            "{} channels in one request (1 to {most})",
            subs.len()
        ));
    }
    for (i, s) in subs.iter().enumerate() {
        if s.rx == 0 || subs[..i].iter().any(|o| o.rx == s.rx) {
            return Err(format!("receive channel {} is 0 or twice", s.rx));
        }
        if !channel_name_ok(s.channel) {
            return Err(format!(
                "{:?}: not a channel name (1-31 printable characters)",
                s.channel
            ));
        }
        if !device_name_ok(s.device, protocol) {
            return Err(format!(
                "{:?}: not a device name (1-31 letters, digits and -)",
                s.device
            ));
        }
    }
    Ok(())
}

fn finish(mut d: Vec<u8>) -> Vec<u8> {
    let len = d.len() as u16;
    d[2..4].copy_from_slice(&len.to_be_bytes());
    d
}

fn header(protocol: u16, id: u16, opcode: u16) -> Vec<u8> {
    let mut d = Vec::with_capacity(128);
    for w in [protocol, 0, id, opcode] {
        d.extend_from_slice(&w.to_be_bytes());
    }
    d
}

/// Sets, legacy batch (§6.1.1): 1–16 channels (numbers up to 255), protocol 0x27FF.
pub fn add_batch(id: u16, subs: &[Sub]) -> Result<Vec<u8>, String> {
    check(subs, inv::LEGACY, BATCH)?;
    if let Some(s) = subs.iter().find(|s| s.rx > 255) {
        return Err(format!(
            "receive channel {}: this request takes 1 to 255",
            s.rx
        ));
    }
    let n = subs.len();
    let mut d = header(inv::LEGACY, id, op::ADD);
    d.extend_from_slice(&[0, 0, 0x02, n as u8]);
    let strings_at = 8 + (4 + 6 * n).max(44);
    let mut strings = Vec::new();
    let mut records = Vec::with_capacity(6 * n);
    for s in subs {
        let ch = strings_at + strings.len();
        strings.extend_from_slice(s.channel.as_bytes());
        strings.push(0);
        let dev = strings_at + strings.len();
        strings.extend_from_slice(s.device.as_bytes());
        strings.push(0);
        records.extend_from_slice(&[0, s.rx as u8]);
        records.extend_from_slice(&(ch as u16).to_be_bytes());
        records.extend_from_slice(&(dev as u16).to_be_bytes());
    }
    d.extend(records);
    d.resize(strings_at, 0);
    d.extend(strings);
    Ok(finish(d))
}

/// Clears, legacy (§6.1.2): the channels' numbers after a u32 count, protocol 0x27FF.
pub fn remove(id: u16, rx: &[u16]) -> Result<Vec<u8>, String> {
    if rx.is_empty() || rx.contains(&0) {
        return Err("no channel, or channel 0".into());
    }
    let mut d = header(inv::LEGACY, id, op::REMOVE);
    d.extend_from_slice(&(rx.len() as u32).to_be_bytes());
    for &c in rx {
        d.extend_from_slice(&u32::from(c).to_be_bytes());
    }
    Ok(finish(d))
}

/// One record of a modern page: a channel set (`Some`) or cleared (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageEntry<'a> {
    pub rx: u16,
    pub to: Option<(&'a str, &'a str)>,
}

/// A modern subscription page (§6.1.3) in the device's own `protocol`, for a device with
/// `rx_count` receive channels (the page's capacity, at most 32), all its records of one
/// `media` type.
pub fn page<'a>(
    protocol: u16,
    id: u16,
    rx_count: u16,
    media: u16,
    entries: &[PageEntry<'a>],
) -> Result<Vec<u8>, String> {
    if !inv::is_modern(protocol) {
        return Err(format!(
            "protocol {protocol:#06x} doesn't take subscription pages"
        ));
    }
    let cap = usize::from(rx_count).min(PAGE_MOST);
    if cap == 0 || entries.is_empty() || entries.len() > cap {
        return Err(format!("{} records in a page of {cap}", entries.len()));
    }
    for (i, e) in entries.iter().enumerate() {
        if e.rx == 0 || entries[..i].iter().any(|o| o.rx == e.rx) {
            return Err(format!("receive channel {} is 0 or twice", e.rx));
        }
        if let Some((ch, dev)) = e.to
            && (!channel_name_ok(ch) || !device_name_ok(dev, protocol))
        {
            return Err(format!(
                "{ch:?} @ {dev:?}: not names a subscription may carry"
            ));
        }
    }
    let mut d = header(protocol, id, op::PAGE);
    d.extend_from_slice(&[0; 8]);
    d.extend_from_slice(&0x0800u16.to_be_bytes());
    d.extend_from_slice(&[cap as u8, entries.len() as u8]);
    let strings_at = 20 + 8 * cap;
    let mut strings: Vec<u8> = Vec::new();
    // 0x280F shares a repeated string; the others write each again (§6.1.3).
    let share = protocol == 0x280F;
    let mut placed: Vec<(&str, u16)> = Vec::new();
    let mut put = |s: &'a str, strings: &mut Vec<u8>| -> u16 {
        if share && let Some(&(_, at)) = placed.iter().find(|(x, _)| *x == s) {
            return at;
        }
        let at = (strings_at + strings.len()) as u16;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        placed.push((s, at));
        at
    };
    let mut records = Vec::with_capacity(8 * entries.len());
    for e in entries {
        let (ch, dev) = match e.to {
            Some((c, dv)) => {
                let a = put(c, &mut strings);
                (a, put(dv, &mut strings))
            }
            None => (0, 0),
        };
        records.extend_from_slice(&e.rx.to_be_bytes());
        records.extend_from_slice(&media.to_be_bytes());
        records.extend_from_slice(&ch.to_be_bytes());
        records.extend_from_slice(&dev.to_be_bytes());
    }
    d.extend(records);
    d.resize(strings_at, 0);
    d.extend(strings);
    Ok(finish(d))
}

/// A write's reply (§6.1.5): its length right, the request's opcode, an accepted protocol
/// for it, result 0x0001; the body isn't read.
pub fn write_accepted(d: &[u8], opcode: u16) -> Result<(), Malformed> {
    const W: &str = "subscription change";
    let h = inv::header(d).ok_or(Malformed {
        what: W,
        why: "not a whole reply".into(),
    })?;
    let protocols: &[u16] = if opcode == op::PAGE {
        &[0x2809, 0x280C, 0x280F]
    } else {
        &[0x27FF, 0x2729, 0x2809]
    };
    let why = if h.opcode != opcode {
        format!("opcode {:#06x}", h.opcode)
    } else if !protocols.contains(&h.protocol) {
        format!("protocol {:#06x}", h.protocol)
    } else if h.result != 0x0001 {
        format!("refused (result {:#06x})", h.result)
    } else {
        return Ok(());
    };
    Err(Malformed { what: W, why })
}

/// Renames (§3.1 and §6's table): the device, a transmit channel, a receive
/// channel.
pub mod rename_op {
    pub const DEVICE: u16 = 0x1001;
    pub const TX: u16 = 0x2013;
    pub const RX_LEGACY: u16 = 0x3001;
    pub const RX_MODERN: u16 = 0x3401;
}

/// A channel's name as a rename may carry it (§6's notes): 1–31 of A–Z, a–z, 0–9, `-`,
/// `:` and `_`, neither `-` nor `:` at either end.
pub fn rename_channel_ok(n: &str) -> bool {
    (1..=31).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'_'))
        && !n.starts_with(['-', ':'])
        && !n.ends_with(['-', ':'])
}

/// The device renamed (§3.1: protocol 0x2809, `00 00`, the name and its NUL).
pub fn rename_device(id: u16, name: &str) -> Result<Vec<u8>, String> {
    if !device_name_ok(name, 0x2809) {
        return Err(format!(
            "{name:?}: 1-31 letters, digits and -, not starting or ending with -"
        ));
    }
    let mut d = header(0x2809, id, rename_op::DEVICE);
    d.extend_from_slice(&[0, 0]);
    d.extend_from_slice(name.as_bytes());
    d.push(0);
    Ok(finish(d))
}

/// A transmit channel renamed (§6: `00 00 02 01 00 00 00 ch`, the name's pointer 0x0018,
/// six zeros, the name and its NUL), in the device's protocol (0x2729 for one of the
/// older family).
pub fn rename_tx(protocol: u16, id: u16, channel: u16, name: &str) -> Result<Vec<u8>, String> {
    rename_checks(channel, name)?;
    let protocol = rename_protocol(protocol);
    let mut d = header(protocol, id, rename_op::TX);
    d.extend_from_slice(&[0, 0, 0x02, 0x01, 0, 0, 0, channel as u8]);
    d.extend_from_slice(&0x0018u16.to_be_bytes());
    d.extend_from_slice(&[0; 6]);
    d.extend_from_slice(name.as_bytes());
    d.push(0);
    Ok(finish(d))
}

/// A receive channel renamed: the older family's form (0x2729, 0x3001: `00 00 02 01 00
/// ch`, the pointer 0x0014, four zeros, the name) or a modern device's (its protocol,
/// 0x3401: `00 00`, six zeros, `06 00 01 01`, the channel, `00 03`, the pointer 0x001A,
/// the name).
pub fn rename_rx(protocol: u16, id: u16, channel: u16, name: &str) -> Result<Vec<u8>, String> {
    rename_checks(channel, name)?;
    let mut d;
    if inv::is_modern(protocol) {
        d = header(rename_protocol(protocol), id, rename_op::RX_MODERN);
        d.extend_from_slice(&[0; 8]);
        d.extend_from_slice(&0x0600u16.to_be_bytes());
        d.extend_from_slice(&0x0101u16.to_be_bytes());
        d.extend_from_slice(&channel.to_be_bytes());
        d.extend_from_slice(&0x0003u16.to_be_bytes());
        d.extend_from_slice(&0x001Au16.to_be_bytes());
    } else {
        d = header(0x2729, id, rename_op::RX_LEGACY);
        d.extend_from_slice(&[0, 0, 0x02, 0x01, 0, channel as u8]);
        d.extend_from_slice(&0x0014u16.to_be_bytes());
        d.extend_from_slice(&[0; 4]);
    }
    d.extend_from_slice(name.as_bytes());
    d.push(0);
    Ok(finish(d))
}

/// The protocol a rename goes in: 0x2729 for the older family; a modern device's own,
/// but 0x2809 for 0x280C (§6's table lists 0x2729, 0x2809 and 0x280F only
/// found it).
fn rename_protocol(protocol: u16) -> u16 {
    match protocol {
        p if !inv::is_modern(p) => 0x2729,
        0x280C => 0x2809,
        p => p,
    }
}

/// A subscription change's reply (§6.1.5): the request's message ID, and
/// [`write_accepted`] (its opcode, a protocol listed for it, result 0x0001 only;
/// 0x8112 and any protocol were taken).
pub fn write_ok(d: &[u8], id: u16, opcode: u16) -> Result<(), String> {
    let h = inv::header(d).ok_or("not a whole reply")?;
    if h.id != id {
        return Err(format!("a reply to another request (ID {:#06x})", h.id));
    }
    write_accepted(d, opcode).map_err(|m| m.why)
}

fn rename_checks(channel: u16, name: &str) -> Result<(), String> {
    if channel == 0 || channel > 255 {
        return Err(format!("channel {channel}: 1 to 255"));
    }
    if !rename_channel_ok(name) {
        return Err(format!(
            "{name:?}: 1-31 letters, digits, -, : and _ (not - or : at either end)"
        ));
    }
    Ok(())
}

/// A rename's or a subscription change's reply (§0.2, §3.1): the request's opcode and
/// message ID, result 0x0001 (or 0x8112, accepted too).
pub fn reply_ok(d: &[u8], id: u16, opcode: u16) -> Result<(), String> {
    let h = inv::header(d).ok_or("not a whole reply")?;
    if h.id != id || h.opcode != opcode {
        return Err(format!("a reply to another request ({:#06x})", h.opcode));
    }
    match h.result {
        0x0001 | 0x8112 => Ok(()),
        r => Err(format!("refused by the device (result {r:#06x})")),
    }
}

/// Sends the request `req` (its ID at bytes 4-5, its opcode at 6-7) to `to` and waits up
/// to `wait` for the reply: from that address, with that ID and opcode (§0.2); `tries`
/// times. Another request's or device's reply is passed over; a receive error (Windows: a
/// stopped device's "connection reset") is no answer. One exchange for the
/// device list's reads and the Node's changes.
pub fn exchange(
    socket: &std::net::UdpSocket,
    to: std::net::SocketAddr,
    req: &[u8],
    tries: usize,
    wait: std::time::Duration,
) -> Result<Vec<u8>, String> {
    use std::time::{Duration, Instant};
    let (Some(id), Some(opcode)) = (req.get(4..6), req.get(6..8)) else {
        return Err("not a request".into());
    };
    let mut buf = vec![0u8; 2048];
    for _ in 0..tries.max(1) {
        socket.send_to(req, to).map_err(|e| format!("{to}: {e}"))?;
        let until = Instant::now() + wait;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            let _ = socket.set_read_timeout(Some(left.max(Duration::from_millis(1))));
            match socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    // Only what came (a short datagram after a longer one isn't the
                    // reply).
                    let d = &buf[..n];
                    if from.ip() == to.ip()
                        && d.get(4..6) == Some(id)
                        && d.get(6..8) == Some(opcode)
                    {
                        return Ok(d.to_vec());
                    }
                }
                // A timeout, a Windows "connection reset" or any other receive error: no
                // answer this try (the pool sweep stops at the first).
                Err(_) => break,
            }
        }
    }
    Err("no answer".into())
}

#[cfg(test)]
mod tests;
