//! Tests of channels: message types, path sinks, and the transfer cap.

use super::*;

#[test]
fn message_types_are_checked() {
    for ok in ["presenter.next-slide", "stage.message", "a", "x_y-2.z"] {
        assert!(check_type(ok).is_ok(), "{ok}");
    }
    for bad in ["", "Upper", "with space", "ü", &"x".repeat(129)] {
        assert!(check_type(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_path_sink_resumes_and_checks_the_hash() {
    let dir = idn_common::testing::TempDir::new("ch-sink");
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 31) as u8).collect();
    let info = FileInfo {
        id: "f".into(),
        name: "f.bin".into(),
        size: data.len() as u64,
        version: crate::hash::sha256_hex(&data),
    };
    let path = dir.join("f.bin");
    let mut s = PathSink::new(&path);
    assert_eq!(s.held().unwrap(), None);
    s.note_version(&info.version).unwrap();
    s.write(&data[..100_000]).unwrap();
    drop(s); // interrupted
    let mut s = PathSink::new(&path);
    assert_eq!(s.held().unwrap(), Some((100_000, info.version.clone())));
    s.write(&data[100_000..]).unwrap();
    s.finish(&info).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), data);
    // A wrong hash is refused and the partial file dropped.
    let mut s = PathSink::new(dir.join("g.bin"));
    s.write(b"not it").unwrap();
    assert!(s.finish(&info).is_err());
    assert_eq!(s.held().unwrap(), None);
}

#[test]
fn the_cap_holds_and_trouble_slows_the_right_transfers() {
    let rt = crate::quic::runtime();
    // The shared cap: 4 MB at 2 MB/s takes about 2 s.
    let cap = TokenBucket::default();
    let t = Instant::now();
    rt.block_on(async {
        for _ in 0..40 {
            cap.take(100_000, 2_000_000.0).await;
        }
    });
    let took = t.elapsed().as_secs_f64();
    // (Above only by a stall: the bucket makes up for late wake-ups, up to a second's
    // worth each, so a loaded host stretches it by its last one alone;
    // 2.6 s was a wall-clock bound such a host could miss.)
    assert!((1.6..6.0).contains(&took), "{took}");

    // Trouble with one device: per device it concerns only that one; for "all
    // transfers" it counts for everyone.
    video_trouble(Some("aa11"));
    assert!(trouble_with(Some("aa11")) && trouble_with(None));
    assert!(!trouble_with(Some("bb22")));
    // Over once the hold has passed.
    if let Some(past) = Instant::now().checked_sub(TROUBLE_HOLD) {
        let mut t = TROUBLE.lock_ok();
        t.by_device.insert("aa11".into(), past);
        drop(t);
        assert!(!trouble_with(Some("aa11")));
    }

    // A transfer slowed by trouble runs at half the speed it had: here 4 MB in its last
    // second, so 2 MB/s. (The speed it had is set, not timed with sleeps a loaded host
    // stretches.)
    let mut p = Pace {
        started: Instant::now() - Duration::from_secs(1),
        sent: 4_000_000,
        slowed: None,
    };
    let t = Instant::now();
    let mut sent = 0u64;
    rt.block_on(async {
        while t.elapsed() < Duration::from_secs(1) {
            p.next(64 << 10, true).await;
            sent += 64 << 10;
        }
    });
    let rate = p.slowed.as_ref().map_or(0.0, |(r, _)| *r);
    assert!((1.9e6..=2.0e6).contains(&rate), "slowed to {rate:.0} B/s");
    // Its bucket holds it there: never above (it starts empty), below only by a take still
    // waiting at the end (the bucket counts the time a late wake-up took).
    let during = sent as f64 / t.elapsed().as_secs_f64();
    assert!(
        (rate * 0.5..=rate * 1.01).contains(&during),
        "{during:.0} B/s slowed to {rate:.0} B/s"
    );
}

#[test]
fn the_tcp_retry_setting_is_kept_within_a_second_and_a_day() {
    assert_eq!(tcp_retry_from(None), TCP_RETRY);
    assert_eq!(tcp_retry_from(Some("x")), TCP_RETRY);
    assert_eq!(tcp_retry_from(Some(" 5 ")), Duration::from_secs(5));
    assert_eq!(tcp_retry_from(Some("0")), Duration::from_secs(1));
    assert_eq!(
        tcp_retry_from(Some("18446744073709551615")),
        Duration::from_secs(24 * 3600)
    );
    assert_eq!(clamp_tcp_retry(Duration::ZERO), Duration::from_secs(1));
    assert_eq!(
        clamp_tcp_retry(Duration::MAX),
        Duration::from_secs(24 * 3600)
    );
    // (No overflow panic, however long.)
    let now = Instant::now();
    assert!(later_by(Duration::MAX) >= now);
}

#[test]
fn a_request_goes_again_only_to_endpoints_it_never_reached() {
    // The main endpoint got it whole (then its connection closed); the program's
    // connection closed before it went out: only the program's is tried again.
    let mut a = calls::Attempts::default();
    a.note(29210, true);
    a.note(29211, false);
    assert_eq!(a.resend(), vec![29211]);
    // An endpoint reached once is never tried again, whatever else failed on it.
    let mut a = calls::Attempts::default();
    a.note(29210, false);
    a.note(29210, true);
    assert!(a.resend().is_empty());
    // Not sent where another answered "unknown": still tried again.
    let mut a = calls::Attempts::default();
    a.note(29210, false);
    a.note(29211, true);
    assert_eq!(a.resend(), vec![29210]);
}

#[test]
fn a_connection_moving_a_file_is_not_idle() {
    // Used longer ago than the idle close: a transfer over 5 minutes.
    let Some(long_ago) = Instant::now().checked_sub(IDLE_CLOSE + Duration::from_secs(1)) else {
        idn_common::testing::skip("host", "up for less than the idle close");
        return;
    };
    let transfers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let last_used = Arc::new(Mutex::new(long_ago));
    assert!(is_idle(*last_used.lock_ok(), 0));
    let busy = Transfer::new(transfers.clone(), last_used.clone());
    assert_eq!(transfers.load(Ordering::Relaxed), 1);
    assert!(!is_idle(
        *last_used.lock_ok(),
        transfers.load(Ordering::Relaxed)
    ));
    // Done: no longer counted, and used just now.
    drop(busy);
    assert_eq!(transfers.load(Ordering::Relaxed), 0);
    assert!(!is_idle(*last_used.lock_ok(), 0));
}
