use super::*;
use crate::device::Identity;
use std::net::Ipv4Addr;

fn dev(rx: usize, tx: usize) -> Device {
    Device::new(
        Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
        rx,
        tx,
    )
}

fn req(opcode: u16, body: &[u8]) -> Vec<u8> {
    let mut d = Vec::new();
    for w in [0x27FFu16, (10 + body.len()) as u16, 0x1234, opcode, 0] {
        d.extend_from_slice(&w.to_be_bytes());
    }
    d.extend_from_slice(body);
    d
}

fn result(r: &[u8]) -> u16 {
    u16_at(r, 8).unwrap()
}

#[test]
fn framing() {
    let mut d = dev(2, 2);
    let r = answer(&mut d, &req(op::NAME, &[])).reply.unwrap();
    assert_eq!(
        &r[..10],
        &[0x27, 0xFF, 0x00, 0x14, 0x12, 0x34, 0x10, 0x02, 0x00, 0x01]
    );
    assert_eq!(&r[10..], b"Booth-IDN\0");
    // +8 not 0, a wrong length, an unknown opcode: no reply.
    let mut bad = req(op::NAME, &[]);
    bad[9] = 1;
    assert_eq!(answer(&mut d, &bad).reply, None);
    let mut short = req(op::NAME, &[]);
    short[3] = 9;
    assert_eq!(answer(&mut d, &short).reply, None);
    assert_eq!(answer(&mut d, &req(0x7777, &[])).reply, None);
}

#[test]
fn counts_as_netaudio_reads_them() {
    let mut d = dev(64, 8);
    let r = answer(&mut d, &req(op::COUNTS, &[])).reply.unwrap();
    // D6 §7.1: TX at 12, RX at 14; the capability word 0x0030 (fixed flow family).
    assert_eq!(u16_at(&r, 10), Some(0x0030));
    assert_eq!(u16_at(&r, 12), Some(8));
    assert_eq!(u16_at(&r, 14), Some(64));
    assert_eq!(r.len(), 10 + 34);
}

/// Checks a receive page as netaudio does (D6 §7.2, v0.4.3+).
fn check_rx_page(r: &[u8], start: u16) -> Vec<(u16, String, Option<String>, u16)> {
    let body = &r[10..];
    let (cap, count) = (usize::from(body[0]), usize::from(body[1]));
    assert!(cap <= 16 && count <= cap);
    assert!(body.len() >= 2 + cap * 20);
    let min = 12 + cap * 20;
    (0..count)
        .map(|i| {
            let at = 12 + 20 * i;
            let n = u16_at(r, at).unwrap();
            assert_eq!(n, start + i as u16);
            let name_p = usize::from(u16_at(r, at + 10).unwrap());
            assert!(name_p >= min && name_p < r.len());
            let dev_p = usize::from(u16_at(r, at + 8).unwrap());
            let from = (dev_p != 0).then(|| {
                assert!(dev_p >= min);
                string_at(r, dev_p).unwrap()
            });
            (
                n,
                string_at(r, name_p).unwrap(),
                from,
                u16_at(r, at + 14).unwrap(),
            )
        })
        .collect()
}

#[test]
fn receive_pages_pass_netaudios_checks() {
    let mut d = dev(40, 2);
    d.rx[1].subscription = Some(Subscription {
        channel: "Mic 1".into(),
        device: "Stage-Box".into(),
    });
    d.rx[1].status = status::UNICAST;
    let mut all = Vec::new();
    let mut s = 1u16;
    loop {
        let r = answer(
            &mut d,
            &req(op::RX_CHANNELS, &[0, 1, (s >> 8) as u8, s as u8, 0, 0]),
        )
        .reply
        .unwrap();
        let page = check_rx_page(&r, s);
        let more = result(&r) == MORE;
        all.extend(page.iter().cloned());
        if !(page.len() == 16 || more) || all.len() >= 40 {
            break;
        }
        s = page.last().unwrap().0 + 1;
    }
    assert_eq!(all.len(), 40);
    assert_eq!(all[1].1, "RX 2");
    assert_eq!(all[1].2.as_deref(), Some("Stage-Box"));
    // Subscribed: 9 in the low half (netaudio's "subscribed").
    assert_eq!(all[1].3, 9);
    // Start 0: refused with 0xFFFF.
    let r = answer(&mut d, &req(op::RX_CHANNELS, &[0, 1, 0, 0, 0, 0]))
        .reply
        .unwrap();
    assert_eq!(result(&r), BAD_START);
}

#[test]
fn transmit_pages_and_names() {
    let mut d = dev(2, 40);
    d.tx[0].name = "Main L".into();
    let r = answer(&mut d, &req(op::TX_CHANNELS, &[0, 1, 0, 1, 0, 0]))
        .reply
        .unwrap();
    assert_eq!(result(&r), MORE);
    let (cap, count) = (usize::from(r[10]), usize::from(r[11]));
    assert_eq!((cap, count), (32, 32));
    // D6 §7.4 (v0.5.7+): names and the availability block after the table, the
    // block 4-aligned, with the rate.
    let table_end = 12 + cap * 8;
    let avail = usize::from(u16_at(&r, 12 + 4).unwrap());
    assert!(avail >= table_end && avail % 4 == 0);
    assert_eq!(u32_at(&r, avail), Some(48_000));
    let name = usize::from(u16_at(&r, 12 + 6).unwrap());
    assert!(name >= table_end);
    assert_eq!(string_at(&r, name).as_deref(), Some("01"));
    // The rest from 33.
    let r2 = answer(&mut d, &req(op::TX_CHANNELS, &[0, 1, 0, 33, 0, 0]))
        .reply
        .unwrap();
    assert_eq!((result(&r2), r2[11]), (OK, 8));
    assert_eq!(u16_at(&r2, 12), Some(33));
    // Friendly names.
    let n = answer(&mut d, &req(op::TX_NAMES, &[0, 1, 0, 1, 0, 40]))
        .reply
        .unwrap();
    assert_eq!(u16_at(&n, 12), Some(1));
    assert_eq!(u16_at(&n, 14), Some(1));
    let p = usize::from(u16_at(&n, 16).unwrap());
    assert!(p >= 12 + usize::from(n[11]) * 6);
    assert_eq!(string_at(&n, p).as_deref(), Some("Main L"));
    // The names from 33, as IDN's reader asks past 32: 33–40 by
    // number, an unrenamed one as "TX n".
    let n2 = answer(&mut d, &req(op::TX_NAMES, &[0, 1, 0, 33, 0, 40]))
        .reply
        .unwrap();
    let names = crate::inventory::parse_tx_names(&n2, 33).unwrap();
    assert_eq!(names.len(), 8);
    assert_eq!(names[0], (33, "TX 33".to_owned()));
}

#[test]
fn info_and_settings() {
    let mut d = dev(2, 2);
    let r = answer(&mut d, &req(op::INFO, &[])).reply.unwrap();
    assert_eq!(u16_at(&r, 10 + 30), Some(0x2729));
    let p = usize::from(u16_at(&r, 10 + 12).unwrap());
    assert_eq!(string_at(&r, p).as_deref(), Some("Booth-IDN"));
    assert_eq!(u16_at(&r, 10 + 16), u16_at(&r, 10 + 12));
    // 0x1100 as netaudio parses it (D6 §1.1): pointers even, past the table.
    let s = answer(&mut d, &req(op::SETTINGS, &[])).reply.unwrap();
    let cap = usize::from(s[10]);
    assert_eq!((cap, s[11]), (6, 6));
    let mut seen = std::collections::BTreeMap::new();
    for i in 0..cap {
        let (p, at) = (
            u16_at(&s, 12 + 4 * i).unwrap(),
            usize::from(u16_at(&s, 14 + 4 * i).unwrap()),
        );
        assert!(p & 0x8000 != 0 && at % 2 == 0 && at >= 12 + cap * 4);
        seen.insert(p, u32_at(&s, at).unwrap());
    }
    assert_eq!(seen[&prop::SAMPLE_RATE], 48_000);
    assert_eq!(seen[&prop::CONFIGURED_LATENCY], 2_000_000);
    // As the device list reads another device's (R.32 stage 2): the query netaudio
    // sends, the reply through every check.
    let s = answer(&mut d, &crate::inventory::settings_request(9))
        .reply
        .unwrap();
    let got = crate::inventory::parse_settings(&s).unwrap();
    assert_eq!(
        (got.rate, got.latency_ns, got.latency_max_ns),
        (Some(48_000), Some(2_000_000), Some(40_000_000))
    );
    // A pointer into the table: refused.
    let mut bad = s.clone();
    bad[14..16].copy_from_slice(&12u16.to_be_bytes());
    assert!(crate::inventory::parse_settings(&bad).is_err());
}

#[test]
fn latency_from_netaudios_request() {
    let mut d = dev(2, 2);
    // D6 §1.1's 0.25 ms vector (outside this device's range: refused), then 5 ms.
    let fixed = [
        0x05, 0x04, 0x82, 0x05, 0x00, 0x20, 0x02, 0x11, 0x00, 0x04, 0x83, 0x01, 0x00, 0x24, 0x03,
        0x10, 0x00, 0x04, 0x83, 0x02, 0x83, 0x06,
    ];
    let with = |ns: u32| {
        let mut b = fixed.to_vec();
        b.extend_from_slice(&ns.to_be_bytes());
        b.extend_from_slice(&ns.to_be_bytes());
        req(op::SET_LATENCY, &b)
    };
    let a = answer(&mut d, &with(250_000));
    assert_eq!(result(a.reply.as_ref().unwrap()), REFUSED);
    let a = answer(&mut d, &with(5_000_000));
    assert_eq!(result(a.reply.as_ref().unwrap()), OK);
    assert_eq!(a.changes, vec![Change::Latency(5_000_000)]);
    assert_eq!(d.rx_latency_ns, 5_000_000);
}

#[test]
fn subscribing_from_netaudios_batch() {
    let mut d = dev(4, 2);
    // D6 §6.1.7's example: RX 1 <- "TX 1" @ "infsrc".
    let mut b = vec![0x02, 0x01, 0x00, 0x01, 0x00, 0x34, 0x00, 0x39];
    b.resize(52 - 10, 0);
    b.extend_from_slice(b"TX 1\0infsrc\0");
    let a = answer(&mut d, &req(op::SUBSCRIBE, &b));
    assert_eq!(result(a.reply.as_ref().unwrap()), OK);
    assert_eq!(a.changes, vec![Change::Subscription(1)]);
    assert_eq!(
        d.rx[0].subscription,
        Some(Subscription {
            channel: "TX 1".into(),
            device: "infsrc".into()
        })
    );
    assert_eq!(d.rx[0].status, status::UNRESOLVED);
    // Names a rename wouldn't take, but another device may have (D6 §6.1).
    for name in ["-X 1", "X 1:", " X 1"] {
        let mut b = b.clone();
        b.truncate(52 - 10);
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(b"\0infsrc\0");
        // (The device's name follows the channel's.)
        let device = (52 + name.len() + 1) as u16;
        b[6..8].copy_from_slice(&device.to_be_bytes());
        let a = answer(&mut d, &req(op::SUBSCRIBE, &b));
        assert_eq!(result(a.reply.as_ref().unwrap()), OK, "{name:?}");
        let sub = d.rx[0].subscription.as_ref().unwrap();
        assert_eq!(
            (sub.channel.as_str(), sub.device.as_str()),
            (name, "infsrc")
        );
    }
    // D6 §6.1.7's remove of RX 1.
    let rm = [
        0x27, 0xFF, 0x00, 0x10, 0x00, 0x06, 0x30, 0x14, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x01,
    ];
    let a = answer(&mut d, &rm);
    assert_eq!(result(a.reply.as_ref().unwrap()), OK);
    assert_eq!(d.rx[0].subscription, None);
    // A channel the device doesn't have: refused, nothing changed.
    let mut rm9 = rm;
    rm9[15] = 9;
    assert_eq!(
        result(answer(&mut d, &rm9).reply.as_ref().unwrap()),
        REFUSED
    );
}

#[test]
fn renames() {
    let mut d = dev(2, 2);
    // D6 §6 table: TX rename, one item, name at 24.
    let mut b = vec![0x02, 0x01, 0, 0, 0, 2, 0, 24, 0, 0, 0, 0, 0, 0];
    b.extend_from_slice(b"Lectern\0");
    let a = answer(&mut d, &req(op::TX_RENAME, &b));
    assert_eq!(a.changes, vec![Change::TxName(2)]);
    assert_eq!(d.tx[1].name, "Lectern");
    // RX rename, name at 20.
    let mut b = vec![0x02, 0x01, 0, 1, 0, 20, 0, 0, 0, 0];
    b.extend_from_slice(b"Pastor\0");
    let a = answer(&mut d, &req(op::RX_RENAME, &b));
    assert_eq!(a.changes, vec![Change::RxName(1)]);
    assert_eq!(d.rx[0].name, "Pastor");
    // Device rename: refused with a space, taken without.
    let a = answer(&mut d, &req(op::RENAME_DEVICE, b"Main Hall\0"));
    assert_eq!(result(a.reply.as_ref().unwrap()), REFUSED);
    let a = answer(&mut d, &req(op::RENAME_DEVICE, b"Main-Hall\0"));
    assert_eq!(
        a.changes,
        vec![Change::DeviceName(Some("Main-Hall".into()))]
    );
    assert_eq!(d.identity.name, "Main-Hall");
    // An output named as another one is (any case), or as another's default name:
    // refused, nothing changed; its own default name is taken.
    for clash in [&b"lectern\0"[..], b"TX 2\0"] {
        let mut b = vec![0x02, 0x01, 0, 0, 0, 1, 0, 24, 0, 0, 0, 0, 0, 0];
        b.extend_from_slice(clash);
        let a = answer(&mut d, &req(op::TX_RENAME, &b));
        assert_eq!(result(a.reply.as_ref().unwrap()), REFUSED, "{clash:?}");
        assert!(a.changes.is_empty());
    }
    let mut b = vec![0x02, 0x01, 0, 0, 0, 1, 0, 24, 0, 0, 0, 0, 0, 0];
    b.extend_from_slice(b"TX 1\0");
    assert_eq!(
        answer(&mut d, &req(op::TX_RENAME, &b)).changes,
        vec![Change::TxName(1)]
    );
}

/// Past 32 outputs: the renamed ones among the 32 names given.
#[test]
fn renamed_outputs_past_32_are_named() {
    let mut d = dev(2, 40);
    d.tx[34].name = "Pulpit".into();
    let (r, b) = tx_names(&d, 1);
    assert_eq!((r, b[0], b[1]), (OK, 32, 32));
    let chans: Vec<u16> = (0..32)
        .map(|i| u16_at(&b, 2 + 6 * i + 2).unwrap())
        .collect();
    assert!(chans.windows(2).all(|w| w[0] < w[1]));
    let at = chans
        .iter()
        .position(|&c| c == 35)
        .expect("channel 35 named");
    let p = usize::from(u16_at(&b, 2 + 6 * at + 4).unwrap());
    // (Pointers count from the datagram, 10 before the body.)
    assert_eq!(string_at(&b, p - 10).as_deref(), Some("Pulpit"));
    assert_eq!(chans[..31], (1..=31).collect::<Vec<u16>>()[..]);
}

#[test]
fn newer_pages_not_available() {
    let mut d = dev(2, 2);
    let mut r = req(0x2400, &[0; 24]);
    r[0..2].copy_from_slice(&0x2809u16.to_be_bytes());
    let a = answer(&mut d, &r).reply.unwrap();
    assert_eq!(
        (u16_at(&a, 0), result(&a), a.len()),
        (Some(0x2809), REFUSED, 10)
    );
    assert_eq!(
        result(&answer(&mut d, &req(0x3400, &[0; 24])).reply.unwrap()),
        REFUSED
    );
}

#[test]
fn fixed_replies() {
    let mut d = dev(2, 2);
    let r = answer(&mut d, &req(op::PORT_RANGES, &[])).reply.unwrap();
    assert_eq!(&r[10..], &[0x38, 0, 0x38, 0xFD, 0x38, 0xFE, 0x38, 0xFF]);
    let r = answer(&mut d, &req(op::TX_FLOWS, &[0, 1, 0, 1, 0, 0]))
        .reply
        .unwrap();
    // No flows: capacity 32, none listed.
    assert_eq!((r[10], r[11]), (32, 0));
    let r = answer(&mut d, &req(op::TX_AVAILABILITY, &[]))
        .reply
        .unwrap();
    assert_eq!(result(&r), REFUSED);
}
