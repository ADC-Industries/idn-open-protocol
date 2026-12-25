use super::*;

/// §3.1's vector, and the channel renames' layouts (§6's table).
#[test]
fn renames_as_the_spec_lays_them_out() {
    assert_eq!(
        rename_device(0, "AVIO").unwrap(),
        hex("28 09 00 0F 00 00 10 01 00 00 41 56 49 4F 00")
    );
    assert!(rename_device(1, "-bad").is_err() && rename_device(1, "").is_err());
    let tx = rename_tx(0x27FF, 7, 3, "Mic").unwrap();
    assert_eq!(&tx[..8], &hex("27 29 00 1C 00 07 20 13")[..]);
    assert_eq!(
        &tx[8..24],
        &hex("00 00 02 01 00 00 00 03 00 18 00 00 00 00 00 00")[..]
    );
    assert_eq!(&tx[24..], b"Mic\0");
    let rx = rename_rx(0x27FF, 7, 5, "Vox").unwrap();
    assert_eq!(
        &rx[..20],
        &hex("27 29 00 18 00 07 30 01 00 00 02 01 00 05 00 14 00 00 00 00")[..]
    );
    assert_eq!(&rx[20..], b"Vox\0");
    let m = rx_modern();
    assert_eq!(
        &m[..26],
        &hex("28 09 00 1E 00 08 34 01 00 00 00 00 00 00 00 00 06 00 01 01 00 05 00 03 00 1A")[..]
    );
    assert!(rename_tx(0x2809, 1, 0, "x").is_err() && rename_rx(0x2809, 1, 2, ":x").is_err());
    let ok = hex("28 09 00 0A 00 08 34 01 00 01");
    assert!(reply_ok(&ok, 8, rename_op::RX_MODERN).is_ok());
    assert!(reply_ok(&ok, 9, rename_op::RX_MODERN).is_err());
}

/// The requests as IDN's own device takes them (crate::arc, from the same spec): each
/// accepted (reply_ok) and done on the device.
#[test]
fn our_device_takes_them() {
    use crate::device::{Device, Identity};
    let mut d = Device::new(
        Identity::idn("Stage-Box", std::net::Ipv4Addr::new(10, 0, 0, 9), 0),
        4,
        4,
    );
    let ask = |d: &mut Device, req: Vec<u8>, id: u16, op: u16| {
        let r = crate::arc::answer(d, &req).reply.expect("a reply");
        // A subscription change's reply as §6.1.5 has it, a rename's as §3.1.
        if matches!(op, op::ADD | op::REMOVE | op::PAGE) {
            write_ok(&r, id, op)
        } else {
            reply_ok(&r, id, op)
        }
    };
    ask(
        &mut d,
        rename_device(11, "Main-Hall").unwrap(),
        11,
        rename_op::DEVICE,
    )
    .unwrap();
    assert_eq!(d.identity.name, "Main-Hall");
    ask(
        &mut d,
        rename_rx(0x27FF, 12, 2, "Pastor").unwrap(),
        12,
        rename_op::RX_LEGACY,
    )
    .unwrap();
    assert_eq!(d.rx[1].name, "Pastor");
    ask(
        &mut d,
        rename_tx(0x27FF, 13, 3, "Main_L").unwrap(),
        13,
        rename_op::TX,
    )
    .unwrap();
    assert_eq!(d.tx[2].name, "Main_L");
    let sub = Sub {
        rx: 1,
        channel: "Mic 1",
        device: "Stage-Box",
    };
    ask(&mut d, add_batch(14, &[sub]).unwrap(), 14, op::ADD).unwrap();
    let s = d.rx[0].subscription.clone().expect("subscribed");
    assert_eq!(
        (s.channel.as_str(), s.device.as_str()),
        ("Mic 1", "Stage-Box")
    );
    ask(&mut d, remove(15, &[1]).unwrap(), 15, op::REMOVE).unwrap();
    assert!(d.rx[0].subscription.is_none());
}

fn rx_modern() -> Vec<u8> {
    rename_rx(0x2809, 8, 5, "Vox").unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    idn_common::hex::unhex(&s).unwrap()
}

/// §6.1.7's examples (computed by the lab from the layouts).
#[test]
fn the_spec_examples() {
    let sub = Sub {
        rx: 1,
        channel: "TX 1",
        device: "infsrc",
    };
    let want = [
        hex("27ff 0040 0005 3010 0000 0201 0001 0034 0039"),
        vec![0; 34],
        hex("5458 2031 0069 6e66 7372 6300"),
    ]
    .concat();
    assert_eq!(add_batch(5, std::slice::from_ref(&sub)).unwrap(), want);
    assert_eq!(
        remove(6, &[1]).unwrap(),
        hex("27ff 0010 0006 3014 0000 0001 0000 0001")
    );
    let set = PageEntry {
        rx: 1,
        to: Some(("TX 1", "infsrc")),
    };
    let want = [
        hex("280f 0060 0007 3410 0000 0000 0000 0000 0800 0801 0001 0003 0054 0059"),
        vec![0; 56],
        hex("5458 2031 0069 6e66 7372 6300"),
    ]
    .concat();
    assert_eq!(page(0x280F, 7, 8, AUDIO, &[set]).unwrap(), want);
    let clear = PageEntry { rx: 2, to: None };
    let want = [
        hex("280f 0054 0008 3410 0000 0000 0000 0000 0800 0801 0002 0003 0000 0000"),
        vec![0; 56],
    ]
    .concat();
    assert_eq!(page(0x280F, 8, 8, AUDIO, &[clear]).unwrap(), want);
}

#[test]
fn names_and_counts_checked() {
    let s = |rx, channel, device| Sub {
        rx,
        channel,
        device,
    };
    assert!(add_batch(1, &[]).is_err());
    assert!(add_batch(1, &[s(0, "TX 1", "box")]).is_err());
    assert!(add_batch(1, &[s(1, "TX 1", "box"), s(1, "TX 2", "box")]).is_err());
    assert!(add_batch(1, &[s(256, "TX 1", "box")]).is_err());
    assert!(add_batch(1, &[s(1, "", "box")]).is_err());
    assert!(add_batch(1, &[s(1, "TX\u{e9}", "box")]).is_err());
    assert!(add_batch(1, &[s(1, "TX 1", "-box")]).is_err());
    assert!(add_batch(1, &[s(1, "TX 1", "a b")]).is_err());
    let long = "x".repeat(32);
    assert!(add_batch(1, &[s(1, "TX 1", &long)]).is_err());
    assert!(add_batch(1, &[s(1, "TX 1", ".")]).is_ok());
    let many: Vec<Sub> = (1..=17).map(|rx| s(rx, "TX 1", "box")).collect();
    assert!(add_batch(1, &many).is_err());
    assert!(add_batch(1, &many[..16]).is_ok());
    // "." isn't for 0x2809; a page is only for the modern protocols.
    let me = PageEntry {
        rx: 1,
        to: Some(("TX 1", ".")),
    };
    assert!(page(0x2809, 1, 8, AUDIO, std::slice::from_ref(&me)).is_err());
    assert!(page(0x280C, 1, 8, AUDIO, std::slice::from_ref(&me)).is_ok());
    assert!(page(0x27FF, 1, 8, AUDIO, &[PageEntry { rx: 1, to: None }]).is_err());
    assert!(remove(1, &[0]).is_err());
}

#[test]
fn a_batch_of_sixteen_starts_its_strings_after_the_records() {
    let subs: Vec<Sub> = (1..=16)
        .map(|rx| Sub {
            rx,
            channel: "Out",
            device: "box",
        })
        .collect();
    let d = add_batch(1, &subs).unwrap();
    // 8 + max(4 + 96, 44) = 108; repeats written again (no sharing).
    let first = u16::from_be_bytes([d[14], d[15]]);
    assert_eq!(first, 108);
    assert_eq!(d.len(), 108 + 16 * (4 + 4));
}

#[test]
fn only_0x280f_shares_strings() {
    let e = |rx| PageEntry {
        rx,
        to: Some(("Out", "box")),
    };
    let shared = page(0x280F, 1, 4, AUDIO, &[e(1), e(2)]).unwrap();
    let apart = page(0x280C, 1, 4, AUDIO, &[e(1), e(2)]).unwrap();
    assert_eq!(shared.len(), 20 + 32 + 8);
    assert_eq!(apart.len(), 20 + 32 + 16);
    assert_eq!(shared[24..28], shared[32..36]);
}

#[test]
fn replies() {
    let reply = |proto: u16, opcode: u16, result: u16| {
        let mut d = inv::request(proto, 3, opcode, &[]);
        d[8..10].copy_from_slice(&result.to_be_bytes());
        d
    };
    assert!(write_accepted(&reply(0x27FF, op::ADD, 1), op::ADD).is_ok());
    assert!(write_accepted(&reply(0x2729, op::REMOVE, 1), op::REMOVE).is_ok());
    assert!(write_accepted(&reply(0x280C, op::PAGE, 1), op::PAGE).is_ok());
    assert!(write_accepted(&reply(0x27FF, op::PAGE, 1), op::PAGE).is_err());
    assert!(write_accepted(&reply(0x27FF, op::ADD, 0x8112), op::ADD).is_err());
    assert!(write_accepted(&reply(0x27FF, op::ADD, 0x22), op::ADD).is_err());
    assert!(write_accepted(&reply(0x27FF, op::REMOVE, 1), op::ADD).is_err());
}

/// The exchange: another request's reply, a short datagram and a reply
/// from another address are passed over; the reply on a second try is taken; one try
/// with no reply is "no answer".
#[test]
fn an_exchange_takes_only_its_own_reply() {
    use std::net::UdpSocket;
    use std::time::{Duration, Instant};
    let device = UdpSocket::bind("127.0.0.1:0").unwrap();
    let to = device.local_addr().unwrap();
    let ours = UdpSocket::bind("127.0.0.1:0").unwrap();
    let req = [0x27, 0x29, 0, 10, 0x12, 0x34, 0x10, 0x00];
    let d = std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        // The first try: answered with another ID, another opcode, then a short
        // datagram; no real reply (so a second try is sent).
        let (_, back) = device.recv_from(&mut buf).unwrap();
        device
            .send_to(&[0x27, 0x29, 0, 10, 0x99, 0x99, 0x10, 0x00], back)
            .unwrap();
        device
            .send_to(&[0x27, 0x29, 0, 10, 0x12, 0x34, 0x20, 0x00], back)
            .unwrap();
        device.send_to(&[0x27, 0x29], back).unwrap();
        // The second try: the reply.
        let (_, back) = device.recv_from(&mut buf).unwrap();
        device
            .send_to(&[0x27, 0x29, 0, 10, 0x12, 0x34, 0x10, 0x00, 0, 1], back)
            .unwrap();
        device
    });
    let got = exchange(&ours, to, &req, 2, Duration::from_millis(300)).unwrap();
    assert_eq!(got, [0x27, 0x29, 0, 10, 0x12, 0x34, 0x10, 0x00, 0, 1]);
    let device = d.join().unwrap();
    // From another address (127.0.0.2 isn't the device's): passed over. Then a short
    // datagram from the device: the other address's ID and opcode are still in the
    // buffer behind it, and must not make it the reply.
    if let Ok(other) = UdpSocket::bind("127.0.0.2:0") {
        let back = ours.local_addr().unwrap();
        other
            .send_to(&[0x27, 0x29, 0, 10, 0x12, 0x34, 0x10, 0x00], back)
            .unwrap();
        device.send_to(&[0x27, 0x29], back).unwrap();
        let start = Instant::now();
        assert_eq!(
            exchange(&ours, to, &req, 1, Duration::from_millis(200)),
            Err("no answer".to_owned())
        );
        assert!(start.elapsed() >= Duration::from_millis(190));
    } else {
        idn_common::testing::skip("network", "no second loopback address (127.0.0.2)");
    }
    drop(device);
    // Nothing comes: no answer after one wait.
    let start = Instant::now();
    assert_eq!(
        exchange(&ours, to, &req, 1, Duration::from_millis(100)),
        Err("no answer".to_owned())
    );
    assert!(start.elapsed() < Duration::from_secs(2));
}
