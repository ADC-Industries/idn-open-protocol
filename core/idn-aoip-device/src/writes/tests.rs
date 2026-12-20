use super::*;

fn hex(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    idn_common::hex::unhex(&s).unwrap()
}

const MAC_A: [u8; 6] = [0x3E, 0x42, 0x27, 0x4C, 0xFF, 0x24];

/// §1.1's two vectors.
#[test]
fn latency_as_the_spec_gives_it() {
    assert_eq!(
        set_latency(0x27FF, 0, ms_to_ns(0.25).unwrap()).unwrap(),
        hex(
            "27 FF 00 28 00 00 11 01 00 00 05 04 82 05 00 20 02 11 00 04 83 01 00 24 03 10 00 04 83 02 83 06 00 03 D0 90 00 03 D0 90"
        )
    );
    let two = set_latency(0x2809, 0x4C11, ms_to_ns(2.0).unwrap()).unwrap();
    assert_eq!(&two[..10], &hex("28 09 00 28 4C 11 11 01 00 00")[..]);
    assert_eq!(&two[32..], &hex("00 1E 84 80 00 1E 84 80")[..]);
    assert!(set_latency(0x2729, 1, 1_000_000).is_err());
    // The choices within the device's range (§1.1).
    assert_eq!(
        latency_choices(250_000, 2_000_000),
        vec![250_000, 500_000, 1_000_000, 2_000_000]
    );
    assert_eq!(ms_to_ns(-1.0), None);
    assert_eq!(ms_to_ns(f64::NAN), None);
    assert_eq!(ms_to_ns(0.15), Some(150_000));
}

/// IDN's own device (the same spec's other side) takes the write and reads it back.
#[test]
fn our_device_takes_the_latency() {
    use crate::device::{Device, Identity};
    let mut d = Device::new(
        Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
        2,
        2,
    );
    let r = crate::arc::answer(&mut d, &set_latency(0x27FF, 5, 5_000_000).unwrap())
        .reply
        .expect("a reply");
    crate::control::reply_ok(&r, 5, SET_LATENCY).unwrap();
    let s = crate::arc::answer(&mut d, &inv::settings_request(6))
        .reply
        .unwrap();
    assert_eq!(inv::parse_settings(&s).unwrap().latency_ns, Some(5_000_000));
}

/// §2.1's layout, §2.2's captured probe, §4.1's probe tail.
#[test]
fn rate_and_encoding() {
    let w = rate_write(7, 96_000).unwrap();
    assert_eq!(w.len(), 40);
    assert_eq!(
        w,
        hex(
            "FFFF 0028 0007 0000 5254 0000 0000 0000 417564696E617465 0727 0081 00000064 00000001 00017700"
        )
    );
    assert!(rate_write(0, 48_000).is_err() && rate_write(1, 0).is_err());
    assert_eq!(
        rate_probe(0x42, MAC_A),
        hex(
            "FF FF 00 28 00 42 00 00 3E 42 27 4C FF 24 00 00 41 75 64 69 6E 61 74 65 07 3A 00 81 00 00 00 64 00 00 00 00 00 00 00 00"
        )
    );
    let e = encoding_write(9, 24).unwrap();
    assert_eq!(&e[8..16], &RT_FIELD);
    assert_eq!(&e[24..], &hex("0727 0083 00000064 00000001 00000018")[..]);
    assert_eq!(
        &encoding_probe(9, MAC_A)[24..],
        &hex("07 3A 00 83 00 00 00 64 00 00 00 00 00 00 00 00")[..]
    );
    // IDN's own device takes the probes as the reads they are (idn-aoip-device.md §4.2).
    use crate::settings::{Asked, asked};
    assert_eq!(asked(&rate_probe(1, MAC_A)), Some(Asked::SampleRate));
    assert_eq!(asked(&encoding_probe(1, MAC_A)), Some(Asked::Encoding));
    assert_eq!(asked(&clock_query(1, MAC_A)), Some(Asked::Clock));
    assert_eq!(
        asked(&clear_config(1, MAC_A, clear::PROBE)),
        Some(Asked::ClearConfig)
    );
}

/// §4.2's layout.
#[test]
fn aes67() {
    let on = aes67_write(3, MAC_A, true);
    assert_eq!(on.len(), 36);
    assert_eq!(&on[8..16], &host_field(MAC_A));
    assert_eq!(&on[24..], &hex("0734 1006 00000064 0001 0001")[..]);
    assert_eq!(&aes67_write(3, MAC_A, false)[32..], &hex("0001 0000")[..]);
    assert_eq!(
        &aes67_probe(3, MAC_A)[24..],
        &hex("073A 1006 00000064 0000 0000")[..]
    );
}

/// §5.1's captured query, and the two writes built on it.
#[test]
fn clock() {
    let mac = [0x84, 0x2f, 0x57, 0x74, 0xe8, 0x6d];
    let want = [
        hex("ffff005c00210000842f5774e86d0000417564696e617465073a002100000064"),
        vec![0; 60],
    ]
    .concat();
    assert_eq!(clock_query(0x0021, mac), want);
    let lead = clock_message(5, mac, clock_mask::LEADER, source::INTERNAL, true);
    assert_eq!(lead.len(), 92);
    assert_eq!(&lead[32..37], &hex("0002 0000 01")[..]);
    let wc = clock_message(6, mac, clock_mask::SOURCE, source::WORD_CLOCK, false);
    assert_eq!(&wc[32..37], &hex("0001 0001 00")[..]);
    assert!(wc[37..].iter().all(|&b| b == 0));
}

/// §3.2's and §6's vectors; clear configuration's layout; §0.5's CMC vector.
#[test]
fn identify_reboot_resets_cmc() {
    assert_eq!(
        identify(0x0bc9),
        hex("ffff00200bc900000000000000000000417564696e6174650731006300000064")
    );
    assert_eq!(
        reboot(0x18a4, MAC_A),
        hex("ffff002418a400003e42274cff240000417564696e617465073a00900000006400010000")
    );
    assert_eq!(
        factory_reset(0x18a4, MAC_A),
        hex("ffff002418a400003e42274cff240000417564696e617465073a00900000006400010001")
    );
    let c = clear_config(4, MAC_A, clear::KEEP_IP);
    assert_eq!(c.len(), 36);
    assert_eq!(&c[24..], &hex("073E 0077 00000064 00000002")[..]);
    assert_eq!(
        cmc_registration(0x1234, [0x00, 0x1D, 0xC1, 0x50, 0x23, 0x68]),
        hex("12 00 00 14 12 34 10 01 00 00 00 00 00 1D C1 50 23 68 00 00")
    );
    let m = model_query([1, 2, 3, 4, 5, 6, 0, 0]);
    assert_eq!(m.len(), 32);
    assert_eq!(&m[4..6], &hex("0FDB")[..]);
    assert_eq!(&m[24..], &hex("0731 0061 0000 0000")[..]);
}

/// The statuses: IDN's own device's (idn-aoip-device.md, the same spec's other side) and ones
/// built from §2.2, §4.2, §5.1, §6's layouts.
#[test]
fn statuses_read() {
    use crate::device::{Device, Identity};
    use crate::settings::{SETTINGS, encoding, kind as k, message, sample_rate};
    let dev = Device::new(
        Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 3),
        2,
        2,
    );
    let m = message(&dev, SETTINGS, 2, k::SAMPLE_RATE, &sample_rate(&dev));
    let c = parse_choice(&m, kind::RATE_STATUS).unwrap();
    assert_eq!((c.current, c.offered.clone()), (48_000, vec![48_000]));
    // Its rate is fixed (mode 0): no write.
    assert!(c.allows(48_000, "sample rate").is_err());
    let e = message(&dev, SETTINGS, 3, k::ENCODING, &encoding(&dev));
    assert_eq!(parse_choice(&e, kind::ENCODING_STATUS).unwrap().current, 24);
    assert!(parse_choice(&e, kind::RATE_STATUS).is_err());

    // A writable device offering two rates.
    let mut s = settings_message(1, ZERO_FIELD, 0x073A, kind::RATE_STATUS, &[0; 4]);
    s.extend_from_slice(&hex("0018 0002 0000BB80 0000BB80 0001 0000"));
    s.resize(24 + 0x18, 0);
    s.extend_from_slice(&hex("0000BB80 00017700"));
    let len = s.len() as u16;
    s[2..4].copy_from_slice(&len.to_be_bytes());
    let c = parse_choice(&s, kind::RATE_STATUS).unwrap();
    assert_eq!(c.offered, vec![48_000, 96_000]);
    assert!(c.allows(96_000, "sample rate").is_ok());
    assert!(c.allows(44_100, "sample rate").is_err());
    // A vector past the end, or at an odd place: rejected.
    let mut short = s.clone();
    short.truncate(s.len() - 4);
    let l = short.len() as u16;
    short[2..4].copy_from_slice(&l.to_be_bytes());
    assert!(parse_choice(&short, kind::RATE_STATUS).is_err());

    // AES67 (§4.2): 0x02 = configured on, not on yet: a restart needed.
    let mut a = settings_message(1, ZERO_FIELD, 0x073A, kind::AES67_STATUS, &[0; 8]);
    a[0x21] = 2;
    let st = parse_aes67(&a).unwrap();
    assert!(st.configured && !st.current && st.reboot_needed());
    a[0x21] = 4;
    assert!(parse_aes67(&a).is_err());

    // Clock (§5.1): revision 0x0730 with an extension at R+0x40 whose caps allow the
    // leader and flags don't lock it; word clock "valid".
    let mut t = vec![0u8; 0x40 - 4 + 32];
    t[8..10].copy_from_slice(&source::INTERNAL.to_be_bytes());
    t[10] = 1;
    t[0x2E - 4..0x2E - 2].copy_from_slice(&0x0040u16.to_be_bytes());
    t[0x40 - 4 + 30..0x40 - 4 + 32].copy_from_slice(&3u16.to_be_bytes());
    let ck = settings_message(1, ZERO_FIELD, 0x0730, kind::CLOCK_STATUS, &t);
    let c = parse_clock(&ck).unwrap();
    assert!(c.leader && c.leader_writable() && c.writable());
    assert_eq!(c.word_clock, Some(3));
    // Locked (flag 0x1000) or caps 0x0020: the leader not writable.
    let mut locked = ck.clone();
    locked[24 + 0x40 + 10..24 + 0x40 + 12].copy_from_slice(&0x1000u16.to_be_bytes());
    assert!(!parse_clock(&locked).unwrap().leader_writable());
    let mut capped = ck.clone();
    capped[24 + 0x40..24 + 0x42].copy_from_slice(&0x0020u16.to_be_bytes());
    assert!(!parse_clock(&capped).unwrap().leader_writable());
    // A subdomain with no NUL: rejected.
    let mut sub = ck.clone();
    sub[24 + 0x40 + 12..24 + 0x40 + 28].fill(b'x');
    assert!(parse_clock(&sub).is_err());

    // Clear configuration (§6): exactly 40 bytes.
    let mut cl = settings_message(1, ZERO_FIELD, 0x073E, kind::CLEAR_STATUS, &[0; 12]);
    cl[0x24..0x28].copy_from_slice(&2u32.to_be_bytes());
    assert_eq!(parse_cleared(&cl).unwrap().executed, 2);
    cl.push(0);
    let l = cl.len() as u16;
    cl[2..4].copy_from_slice(&l.to_be_bytes());
    assert!(parse_cleared(&cl).is_err());

    // Capabilities (§6.5.4): identify off, the rate on, word clock read only.
    let mut md = settings_message(1, ZERO_FIELD, 0x070A, kind::MODEL_STATUS, &[0; 0x40]);
    md[24 + 0x1C..24 + 0x20].copy_from_slice(&cap::RATE.to_be_bytes());
    md[24 + 0x3C..24 + 0x40].copy_from_slice(&cap::RO_WORD_CLOCK.to_be_bytes());
    let cp = parse_caps(&md).unwrap();
    assert!(cp.lacks(cap::IDENTIFY) && !cp.lacks(cap::RATE));
    assert_eq!(cp.read_only, Some(cap::RO_WORD_CLOCK));
    assert!(!Caps::default().lacks(cap::IDENTIFY));
}

#[test]
fn the_cmc_reply() {
    let dev = Ipv4Addr::new(10, 0, 0, 9);
    let reply = |records: &[(Ipv4Addr, u16)], result: u16| {
        let mut d = hex("1200 0000 0001 1001");
        d.extend_from_slice(&result.to_be_bytes());
        d.extend_from_slice(&[0; 10]);
        d.extend_from_slice(&(records.len() as u16).to_be_bytes());
        d.extend_from_slice(&[0; 2]);
        for (ip, port) in records {
            d.extend_from_slice(&ip.octets());
            d.extend_from_slice(&port.to_be_bytes());
            d.extend_from_slice(&[0; 2]);
        }
        let l = d.len() as u16;
        d[2..4].copy_from_slice(&l.to_be_bytes());
        d
    };
    assert_eq!(cmc_port(&reply(&[(dev, 8700)], 1), dev), Some(8700));
    assert_eq!(cmc_port(&reply(&[(dev, 8700)], 0x22), dev), None);
    assert_eq!(
        cmc_port(&reply(&[(Ipv4Addr::new(10, 0, 0, 8), 8700)], 1), dev),
        None
    );
    assert_eq!(cmc_port(&reply(&[(dev, 1), (dev, 2)], 1), dev), None);
    assert_eq!(
        cmc_port(&reply(&[(Ipv4Addr::UNSPECIFIED, 1), (dev, 9000)], 1), dev),
        Some(9000)
    );
}

/// The lab gate: a command not checked yet is refused without the
/// switch; with it, every one is offered.
#[test]
fn the_gate() {
    for c in Command::ALL {
        if !CHECKED.contains(&c) {
            let e = gate(c, false).unwrap_err();
            assert!(e.contains("not checked on real equipment yet (lab "), "{e}");
        }
        assert!(gate(c, true).is_ok());
        assert_eq!(Command::from_op(c.op()), Some(c));
    }
    assert_eq!(offered_ops(false).len(), CHECKED.len());
    assert_eq!(offered_ops(true).len(), Command::ALL.len());
    assert_eq!(Command::from_op("subscribe"), None);
}

/// Reboot and the resets need the device's current name; the others don't.
#[test]
fn dangerous_ones_are_confirmed() {
    for c in [Command::Reboot, Command::FactoryReset, Command::ClearConfig] {
        assert!(c.dangerous());
        assert!(confirmed(c, "Stage-Box", "").is_err());
        assert!(confirmed(c, "Stage-Box", "stage-box").is_err());
        assert!(confirmed(c, "Stage-Box", "Other").is_err());
        assert!(confirmed(c, "", "").is_err());
        assert!(confirmed(c, "Stage-Box", " Stage-Box ").is_ok());
    }
    assert!(confirmed(Command::Rate, "Stage-Box", "").is_ok());
    assert!(!Command::Identify.dangerous());
}
