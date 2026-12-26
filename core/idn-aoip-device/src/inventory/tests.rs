use super::*;

/// A reply: header with `result`, then `body`.
fn reply(protocol: u16, opcode: u16, result: u16, body: &[u8]) -> Vec<u8> {
    let mut d = request(protocol, 7, opcode, body);
    d[8..10].copy_from_slice(&result.to_be_bytes());
    d
}

#[test]
fn requests_match_the_spec_vectors() {
    // §7.1 and §7.2's vectors.
    assert_eq!(
        counts_request(1),
        [0x27, 0xFF, 0x00, 0x0A, 0x00, 0x01, 0x10, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        rx_page_request(0x1234, 1),
        [
            0x27, 0xFF, 0x00, 0x10, 0x12, 0x34, 0x30, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01,
            0x00, 0x00
        ]
    );
    assert_eq!(tx_page_request(1, 33).len(), 16);
    assert_eq!(tx_names_request(1, 8)[10..], [0, 1, 0, 1, 0, 8]);
}

#[test]
fn arc_protocol_from_the_version() {
    assert_eq!(arc_protocol(Some("2.7.41")), 0x2729);
    assert_eq!(arc_protocol(Some("2.8.9")), 0x2809);
    assert_eq!(arc_protocol(Some("2.8.10")), 0x2809);
    assert_eq!(arc_protocol(Some("2.8.99")), 0x280F);
    assert_eq!(arc_protocol(Some("2.7.255")), 0x27FF);
    assert_eq!(arc_protocol(Some("9.9.9")), 0x280F);
    assert_eq!(arc_protocol(Some("2.7")), LEGACY);
    assert_eq!(arc_protocol(None), LEGACY);
    assert_eq!(arc_protocol(Some("1.0.0")), LEGACY);
    assert!(is_modern(arc_protocol(Some("2.8.12"))));
}

/// §4.2's ARC readback: property 0x0063 inline, 3 on, 1 off, any other unknown.
#[test]
fn aes67_as_the_settings_reply_says() {
    let with = |v: u16| {
        let mut body = vec![1, 1];
        body.extend_from_slice(&0x0063u16.to_be_bytes());
        body.extend_from_slice(&v.to_be_bytes());
        parse_settings(&reply(0x2809, 0x1100, 1, &body))
            .unwrap()
            .aes67
    };
    assert_eq!(with(3), Some(true));
    assert_eq!(with(1), Some(false));
    assert_eq!(with(0), None);
    assert_eq!(with(2), None);
}

#[test]
fn counts_and_name() {
    let d = reply(0x27FF, op::COUNTS, 1, &[0, 0, 0, 8, 0, 4]);
    assert_eq!(parse_counts(&d), Ok(Counts { tx: 8, rx: 4 }));
    // A wrong opcode, a failed result, too short, a lying length: refused.
    assert!(parse_counts(&reply(0x27FF, op::NAME, 1, &[0; 6])).is_err());
    assert!(parse_counts(&reply(0x27FF, op::COUNTS, 0x22, &[0; 6])).is_err());
    assert!(parse_counts(&reply(0x27FF, op::COUNTS, 1, &[0; 4])).is_err());
    let mut lying = d.clone();
    lying[3] += 1;
    assert!(parse_counts(&lying).is_err());
    assert!(parse_counts(&reply(0x1234, op::COUNTS, 1, &[0; 6])).is_err());
    assert_eq!(
        parse_name(&reply(0x27FF, op::NAME, 1, b"Stage-Box\0")).as_deref(),
        Ok("Stage-Box")
    );
    assert!(parse_name(&reply(0x27FF, op::NAME, 1, b"Stage\0x")).is_err());
    assert!(parse_name(&reply(0x27FF, op::NAME, 1, b"Stage")).is_err());
}

/// A receive page from `start`: `n` channels in a table of `cap`, each named
/// "rN", channel 2 subscribed to "Mic@Box".
fn rx_page(start: u16, n: usize, cap: usize, result: u16) -> Vec<u8> {
    let mut body = vec![cap as u8, n as u8];
    body.resize(2 + cap * 20, 0);
    let mut strings = Vec::new();
    let put = |s: &str, strings: &mut Vec<u8>| {
        let at = 12 + cap * 20 + strings.len();
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        at as u16
    };
    for i in 0..n {
        let ch = start + i as u16;
        let name = put(&format!("r{ch}"), &mut strings);
        let r = 2 + i * 20;
        body[r..r + 2].copy_from_slice(&ch.to_be_bytes());
        body[r + 10..r + 12].copy_from_slice(&name.to_be_bytes());
        if ch == 2 {
            let c = put("Mic", &mut strings);
            let dev = put("Box", &mut strings);
            body[r + 6..r + 8].copy_from_slice(&c.to_be_bytes());
            body[r + 8..r + 10].copy_from_slice(&dev.to_be_bytes());
            body[r + 14..r + 16].copy_from_slice(&9u16.to_be_bytes());
        }
    }
    body.extend(strings);
    reply(0x27FF, op::RX_PAGE, result, &body)
}

#[test]
fn receive_pages() {
    let p = parse_rx_page(&rx_page(1, 4, 16, 1), 1).unwrap();
    assert_eq!(p.items.len(), 4);
    assert_eq!(p.items[1].name, "r2");
    assert_eq!(p.items[1].source_device.as_deref(), Some("Box"));
    assert_eq!(p.items[1].source_channel.as_deref(), Some("Mic"));
    assert_eq!(p.items[1].subscription_status, 9);
    assert_eq!(p.items[0].source_device, None);
    assert_eq!(next_rx_start(&p, 4, 4), None);
    // Full pages go on, from the last channel + 1.
    let full = parse_rx_page(&rx_page(17, 16, 16, 1), 17).unwrap();
    assert_eq!(next_rx_start(&full, 32, 40), Some(33));
    assert_eq!(next_rx_start(&full, 32, 32), None);
    // A page not starting where asked, capacity over 16, more said on an empty page,
    // a name pointing into the table: refused.
    assert!(parse_rx_page(&rx_page(2, 4, 16, 1), 1).is_err());
    assert!(parse_rx_page(&rx_page(1, 4, 17, 1), 1).is_err());
    assert!(parse_rx_page(&rx_page(1, 0, 16, MORE), 1).is_err());
    let mut d = rx_page(1, 4, 16, 1);
    d[12 + 10..12 + 12].copy_from_slice(&20u16.to_be_bytes());
    assert!(parse_rx_page(&d, 1).is_err());
    // An empty page of the right size is no channels.
    assert_eq!(
        parse_rx_page(&rx_page(1, 0, 16, 1), 1).unwrap().items,
        vec![]
    );
    assert_eq!(
        parse_rx_page(&rx_page(1, 0, 0, 1), 1).unwrap().items,
        vec![]
    );
}

/// Transmit names, layout A: `n` names "tN" from channel `start`.
fn tx_names_a(start: u16, n: usize) -> Vec<u8> {
    let mut body = vec![0, 0];
    let first = 12 + n * 6;
    let mut strings = Vec::new();
    for i in 0..n {
        let at = (first + strings.len()) as u16;
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&(start + i as u16).to_be_bytes());
        body.extend_from_slice(&at.to_be_bytes());
        strings.extend_from_slice(format!("t{}", usize::from(start) + i).as_bytes());
        strings.push(0);
    }
    body.extend(strings);
    reply(0x27FF, op::TX_NAMES, 1, &body)
}

#[test]
fn transmit_names() {
    let names = parse_tx_names(&tx_names_a(1, 3), 1).unwrap();
    assert_eq!(
        names,
        vec![(1, "t1".into()), (2, "t2".into()), (3, "t3".into())]
    );
    assert_eq!(
        parse_tx_names(&reply(0x27FF, op::TX_NAMES, 1, &[0, 0]), 1),
        Ok(vec![])
    );
    assert!(parse_tx_names(&reply(0x27FF, op::TX_NAMES, MORE, &[0, 0]), 1).is_err());
    // A page from channel 33: held to start there, not at 1.
    let page = tx_names_a(33, 2);
    assert_eq!(
        parse_tx_names(&page, 33),
        Ok(vec![(33, "t33".into()), (34, "t34".into())])
    );
    assert!(parse_tx_names(&page, 1).is_err());
    // Layout B: capacity 4, two named, channels 3 and 1.
    let mut body = vec![4, 2];
    let min = 12 + 2 * 6;
    body.extend_from_slice(&[0, 0, 0, 3]);
    body.extend_from_slice(&(min as u16).to_be_bytes());
    body.extend_from_slice(&[0, 0, 0, 1]);
    body.extend_from_slice(&(min as u16 + 3).to_be_bytes());
    body.extend_from_slice(b"t3\0t1\0");
    let names = parse_tx_names(&reply(0x27FF, op::TX_NAMES, 1, &body), 1).unwrap();
    assert_eq!(names, vec![(3, "t3".into()), (1, "t1".into())]);
    // A channel twice: refused.
    body[6..8].copy_from_slice(&3u16.to_be_bytes());
    assert!(parse_tx_names(&reply(0x27FF, op::TX_NAMES, 1, &body), 1).is_err());
}

/// A transmit page, layout A: `n` channels from `start`, a terminator when under 32,
/// one metadata block at 48 kHz, then the names.
fn tx_page_a_of(start: u16, n: usize) -> Vec<u8> {
    let term = n < TX_PAGE;
    let records_end = 12 + (n + usize::from(term)) * 8;
    // The metadata block between the records and the names; with a terminator the
    // first name sits 4 bytes after it, so the block goes after the names then.
    let mut body = vec![0, 0];
    let names_at = if term {
        records_end - 8 + 4
    } else {
        records_end + 16
    };
    let mut strings = Vec::new();
    let mut name_ptrs = Vec::new();
    for i in 0..n {
        name_ptrs.push((names_at + strings.len()) as u16);
        strings.extend_from_slice(format!("t{}", start as usize + i).as_bytes());
        strings.push(0);
    }
    let meta = if term {
        (names_at + strings.len()).div_ceil(4) * 4
    } else {
        records_end
    } as u16;
    for (i, ptr) in name_ptrs.iter().enumerate() {
        body.extend_from_slice(&(start + i as u16).to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(&meta.to_be_bytes());
        body.extend_from_slice(&ptr.to_be_bytes());
    }
    let mut block = vec![0u8; 16];
    block[..4].copy_from_slice(&48_000u32.to_be_bytes());
    block[6..8].copy_from_slice(&24u16.to_be_bytes());
    if term {
        body.extend_from_slice(&[0, 0, 0, 0]);
        body.extend(&strings);
        while 10 + body.len() < usize::from(meta) {
            body.push(0);
        }
        body.extend(block);
    } else {
        body.extend(block);
        body.extend(&strings);
    }
    reply(0x27FF, op::TX_PAGE, 1, &body)
}

#[test]
fn transmit_pages_layout_a() {
    let p = parse_tx_page(&tx_page_a_of(1, 3), 1).unwrap();
    assert_eq!(p.items.len(), 3);
    assert_eq!(p.items[2].name.as_deref(), Some("t3"));
    assert_eq!(p.items[0].sample_rate, Some(48_000));
    assert_eq!(next_tx_start(&p, 0), None);
    let full = parse_tx_page(&tx_page_a_of(33, 32), 33).unwrap();
    assert_eq!(full.items.len(), 32);
    assert_eq!(next_tx_start(&full, 0), Some(65));
    // Asked from another channel: refused.
    assert!(parse_tx_page(&tx_page_a_of(1, 3), 2).is_err());
}

#[test]
fn transmit_pages_layout_b() {
    // Capacity 2, two rows: names after the table, one without a name.
    let cap = 2;
    let table_end = 12 + cap * 8;
    let mut body = vec![cap as u8, 2];
    body.extend_from_slice(&[0, 1, 0, 0, 0, 0]);
    body.extend_from_slice(&(table_end as u16).to_be_bytes());
    body.extend_from_slice(&[0, 2, 0, 0, 0, 0, 0, 0]);
    body.extend_from_slice(b"Left\0");
    let d = reply(0x27FF, op::TX_PAGE, 1, &body);
    let p = parse_tx_page(&d, 1).unwrap();
    assert_eq!(p.items[0].name.as_deref(), Some("Left"));
    assert_eq!(p.items[1].name, None);
    // A name pointing into the table: refused.
    let mut bad_ptr = d.clone();
    bad_ptr[12 + 6..12 + 8].copy_from_slice(&14u16.to_be_bytes());
    assert!(parse_tx_page(&bad_ptr, 1).is_err());
    // Two names overlapping (one starting inside the other): refused.
    let mut overlap = d.clone();
    overlap[12 + 8 + 6..12 + 8 + 8].copy_from_slice(&(table_end as u16 + 1).to_be_bytes());
    assert!(parse_tx_page(&overlap, 1).is_err());
    // The same name shared by two rows is the same object: allowed.
    let mut shared = d;
    shared[12 + 8 + 6..12 + 8 + 8].copy_from_slice(&(table_end as u16).to_be_bytes());
    assert_eq!(
        parse_tx_page(&shared, 1).unwrap().items[1].name.as_deref(),
        Some("Left")
    );
}
