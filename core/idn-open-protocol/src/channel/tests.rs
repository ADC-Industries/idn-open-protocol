//! Tests of channels: message types, path sinks, and the transfer cap.

use super::*;
use crate::fetch::Described;

#[path = "../../tests/common/fetch_cases.rs"]
mod fetch_cases;
use fetch_cases::{Case, End, ID, cases};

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

/// An empty file arrives as one, though no byte of it is ever written; checked as any other.
#[test]
fn a_path_sink_keeps_an_empty_file() {
    let dir = idn_common::testing::TempDir::new("ch-sink-empty");
    let mut info = FileInfo {
        id: "f".into(),
        name: "f.bin".into(),
        size: 0,
        version: crate::hash::sha256_hex(b""),
    };
    let path = dir.join("sub").join("f.bin");
    let mut s = PathSink::new(&path);
    s.begin(&info).unwrap();
    s.finish(&info).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    let left: Vec<_> = std::fs::read_dir(dir.join("sub")).unwrap().collect();
    assert_eq!(left.len(), 1, "nothing beside it: {left:?}");
    // Said to be empty, with another file's hash.
    info.version = crate::hash::sha256_hex(b"x");
    let other = dir.join("g.bin");
    let mut s = PathSink::new(&other);
    s.begin(&info).unwrap();
    let e = s.finish(&info).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert!(!other.exists());
    assert_eq!(s.held().unwrap(), None);
    // A file with bytes, none of which came, is no empty file.
    info.size = 1;
    assert!(s.finish(&info).is_err());
    assert!(!other.exists());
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

/// A transfer that fills a path of 10 Mbit/s for `secs`, on made-up time; `base`: the path's
/// round trip at a time, with nothing waiting. For each round trip: when, as it is smoothed,
/// and the window in packets.
fn a_transfer(secs: u64, base: impl Fn(Duration) -> Duration) -> Vec<(Duration, Duration, u64)> {
    const RATE: f64 = 1_250_000.0;
    const PACKET: u64 = 1200;
    let t0 = Instant::now();
    let mut c = Ledbat::new(t0, PACKET);
    let (mut now, mut smoothed) = (Duration::ZERO, base(Duration::ZERO));
    let mut out = Vec::new();
    while now < Duration::from_secs(secs) {
        let window = c.window();
        // What is more than the path holds waits before it.
        let trip = base(now).max(Duration::from_secs_f64(window as f64 / RATE));
        // Every second packet is acknowledged.
        let acks = (window / (2 * PACKET)).max(1);
        for _ in 0..acks {
            now += trip / acks as u32;
            smoothed = (smoothed * 7 + trip) / 8;
            let at = t0 + now;
            c.acked(at, at, window / acks, false, smoothed);
        }
        out.push((now, smoothed, c.window() / PACKET));
    }
    out
}

/// A path whose delay rose for good isn't taken for one long queue for the rest of the
/// connection, which left the transfer two packets a round trip.
#[test]
fn a_transfer_gets_its_speed_back_on_a_path_that_became_longer() {
    let secs = Duration::from_secs;
    let trips = a_transfer(300, |t| {
        Duration::from_millis(if t < secs(30) { 10 } else { 200 })
    });
    let window = |at: u64| trips.iter().find(|t| t.0 >= secs(at)).unwrap().2;
    assert_eq!(window(90), 2, "counted as queueing first");
    // 200 ms of the path hold 208 packets.
    assert!(window(290) > 150, "{} packets", window(290));
}

/// The queue a long transfer keeps itself is not taken for the path's delay as time goes by:
/// it stays within its target (and would grow by that every few minutes).
#[test]
fn the_queue_of_a_long_transfer_does_not_grow() {
    let trips = a_transfer(1200, |_| Duration::from_millis(10));
    let most = trips.iter().map(|t| t.1).max().unwrap();
    assert!(most < Duration::from_millis(50), "{most:?}");
    let (.., window) = trips.last().unwrap();
    assert!(*window > 20, "{window} packets: it goes on");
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

/// One case of the table over a connection of the channel: what the fetch came to, and
/// whether the holder saw the file taken whole.
fn fetched(c: &Case, sink: &mut PathSink, quic: bool) -> (io::Result<FileInfo>, bool) {
    if let Some((bytes, version)) = &c.held {
        sink.note_version(version).unwrap();
        sink.write(bytes).unwrap();
    }
    let (status, body, bytes) = (c.status, c.body.clone(), c.bytes.clone());
    crate::quic::runtime().block_on(async {
        let stall = Duration::from_secs(10);
        let (mine, holder) = if quic { quic_pair().await } else { wire_pair() };
        let script = tokio::spawn(async move {
            let (mut tx, mut rx) = holder.accept_bi().await.unwrap();
            let mut op = [0u8; 1];
            rx.read_exact(&mut op).await.unwrap();
            let (kind, ask) = read_message(&mut rx).await.unwrap();
            // (A fetcher that has heard enough lets go of the stream.)
            let _ = write_reply(&mut tx, status, body.as_bytes()).await;
            let _ = tx.write_all(&bytes).await;
            let _ = tx.finish().await;
            let taken = taken(&mut tx, &mut rx, "the fetcher", stall).await;
            (op[0], kind, String::from_utf8(ask).unwrap(), taken.is_ok())
        });
        let r = fetch_into(
            mine.clone(),
            Wanted::file(ID, None),
            sink,
            &mut |_, _| {},
            stall,
        )
        .await;
        let (op, kind, ask, taken) = tokio::time::timeout(stall, script)
            .await
            .expect("the holder's side ends")
            .unwrap();
        assert_eq!((op, kind.as_str()), (3, "idn.file"), "{}", c.what);
        assert_eq!(ask, c.ask, "{}", c.what);
        drop(mine);
        (r, taken)
    })
}

/// The table of fetches ([`fetch_cases`]) over the channel, over TCP; the machine link's
/// tests run the same.
#[test]
fn the_fetch_table_over_the_channel() {
    fetch_table(false);
}

/// The same over QUIC, where a stream that ends without a word is an earlier version's.
#[test]
fn the_fetch_table_over_quic() {
    fetch_table(true);
}

/// A fetcher of an earlier version over QUIC, which ended its side as it asked: the file is
/// taken once the transport says that all of it arrived, not when the fetcher stopped it.
#[test]
fn an_earlier_fetcher_is_heard_by_its_transport() {
    let limit = Duration::from_secs(10);
    let run = async {
        let (mine, holder) = quic_pair().await;
        for stops in [false, true] {
            let (mut tx, mut rx) = mine.open_bi().await.unwrap();
            tx.write_all(b"ask").await.unwrap();
            tx.finish().await.unwrap();
            let (mut to, mut from) = holder.accept_bi().await.unwrap();
            from.read_exact(&mut [0u8; 3]).await.unwrap();
            if stops {
                rx.stop(0);
                // (Until the stop has come.)
                while to.write_all(b"x").await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } else {
                to.write_all(b"the file").await.unwrap();
                to.finish().await.unwrap();
                assert_eq!(rx.read_len(8).await.unwrap(), b"the file");
                assert_eq!(rx.read(&mut [0u8; 1]).await.unwrap(), None);
            }
            let r = taken(&mut to, &mut from, "it", limit).await;
            match r {
                Ok(()) => assert!(!stops),
                Err(e) => assert!(stops && e.to_string().contains("stopped"), "{e}"),
            }
        }
    };
    crate::quic::runtime()
        .block_on(async { tokio::time::timeout(limit * 2, run).await })
        .expect("in time");
}

fn fetch_table(quic: bool) {
    let dir = idn_common::testing::TempDir::new("ch-table");
    for (i, c) in cases(crate::hash::sha256_hex).iter().enumerate() {
        let path = dir.join(format!("{i}.bin"));
        let mut sink = PathSink::new(&path);
        let (r, taken) = fetched(c, &mut sink, quic);
        match (&c.end, r) {
            (End::Whole(bytes), Ok(info)) => {
                assert_eq!(info.size, bytes.len() as u64, "{}", c.what);
                assert_eq!((info.id.as_str(), info.name.as_str()), (ID, "a.bin"));
                assert!(std::fs::read(&path).unwrap() == *bytes, "{}", c.what);
                assert!(taken, "{}: the holder hears it", c.what);
            }
            (End::No { kind, last }, Err(e)) => {
                assert_eq!(e.kind(), *kind, "{}: {e}", c.what);
                assert_eq!(fetch::is_final_answer(&e), *last, "{}: {e}", c.what);
                assert!(!path.exists(), "{}", c.what);
                assert!(!taken, "{}: not told as taken", c.what);
                if let Some(n) = c.kept {
                    let held = PathSink::new(&path).held().unwrap();
                    assert_eq!(held.map_or(0, |(n, _)| n), n as u64, "{}", c.what);
                }
            }
            (_, r) => panic!("{}: {r:?}", c.what),
        }
    }
}

/// The exchange's messages as they are on the channel, byte for byte: devices of another
/// version read them.
#[test]
fn the_fetch_messages_on_the_channel_byte_for_byte() {
    let ask = format!(r#"<idn_fetch id="{ID}" offset="0"/>"#);
    let mut want = vec![3, 8, 0];
    want.extend(b"idn.file");
    want.extend([35, 0, 0, 0]);
    want.extend(ask.as_bytes());
    assert_eq!(header(OP_FETCH, "idn.file", ask.as_bytes()), want);

    let v = "0f".repeat(32);
    let info = FileInfo {
        id: "a&b".into(),
        name: "Sunday/\"x\".mp4".into(),
        size: 70_000,
        version: v.clone(),
    };
    let xml = description(&info);
    assert_eq!(
        xml,
        format!(
            r#"<idn_file id="a&amp;b" name="Sunday/&quot;x&quot;.mp4" size="70000" version="{v}"/>"#
        )
    );
    assert_eq!(
        Described::parse(xml.as_bytes()).and_then(|f| checked(f, None)),
        Some(info)
    );
    assert_eq!(
        (ST_OK, ST_ERROR, ST_UNKNOWN, ST_REFUSED, ST_CHANGED),
        (0, 1, 2, 3, 4)
    );

    let answer = crate::quic::runtime().block_on(async {
        let (mine, holder) = wire_pair();
        let (mut tx, _rx) = mine.open_bi().await.unwrap();
        write_reply(&mut tx, 4, b"<x/>").await.unwrap();
        let (_tx, mut rx) = holder.accept_bi().await.unwrap();
        rx.read_len(9).await
    });
    assert_eq!(answer.unwrap(), b"\x04\x04\0\0\0<x/>");
}

/// A file's name that would leave the folder it is written in is refused, in a fetch's
/// answer and in a push's offer; one naming a folder below it is not.
#[test]
fn a_name_that_leaves_its_folder_is_refused() {
    let file = |name: &str| {
        let f = Described {
            id: Some(ID.into()),
            name: name.into(),
            size: 3,
            version: "0f".repeat(32),
        };
        checked(f, None).map(|f| f.name)
    };
    for bad in ["../x", "/etc/passwd", "a/../../x", "..", "a\\b", "a\0b"] {
        assert_eq!(file(bad), None, "{bad:?}");
    }
    for ok in ["x.mp4", "Sunday/x.mp4", "a..b", ""] {
        assert_eq!(file(ok).as_deref(), Some(ok));
    }
}
