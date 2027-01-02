use super::*;

#[test]
fn the_nodes_refusal_reads_plainly() {
    let e = quinn::ConnectionError::TransportError(quinn_proto::TransportError {
        code: quinn::TransportErrorCode::crypto(80),
        frame: None,
        reason: format!(
            "unexpected error: {}: IDN Node: this program waits for approval on the IDN Node (idn-node set program-allow=PATH, or the application carrying it) (approval)",
            crate::trust::pki::NODE_SIGNING
        ),
    });
    let e = connect_error(&e);
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        e.to_string(),
        "IDN Node: this program waits for approval on the IDN Node (idn-node set program-allow=PATH, or the application carrying it) (approval)"
    );
}
use crate::carrier::testing::{is_retry, stalling_relays};
use std::io::{Read, Write};

type Got = Arc<Mutex<Vec<(MediaKind, Frame)>>>;

fn sink() -> (Sink, Got) {
    let got: Got = Default::default();
    let g = got.clone();
    (
        Arc::new(move |k, _, f| {
            if let Ok(f) = f {
                g.lock_ok().push((k, f));
            }
        }),
        got,
    )
}

fn server(secure: Option<SecureConfig>) -> (LinkServer, std::sync::mpsc::Receiver<Accepted>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = Mutex::new(tx);
    let s = LinkServer::bind(0, LinkConfig::ephemeral(), secure, move |a| {
        let _ = tx.lock_ok().send(a);
    })
    .unwrap();
    (s, rx)
}

fn dial(port: u16, secure: Option<&SecureConfig>, sink: Sink) -> io::Result<LinkClient> {
    connect(
        SocketAddr::from(([127, 0, 0, 1], port)),
        &LinkConfig::ephemeral(),
        secure,
        Limits::default(),
        sink,
        Duration::from_secs(3),
    )
}

/// Being behind shows as round-trip time above the path's floor.
#[test]
fn queueing_delay_is_the_round_trip_above_its_floor() {
    assert_eq!(super::queueing(300, 300), 0);
    assert_eq!(super::queueing(565_000, 300), 564_700);
    // The floor is the lowest seen, so a measurement below it is no queueing.
    assert_eq!(super::queueing(200, 300), 0);
}

/// The floor rises again with the path's base delay (one that only falls counts all of a
/// slower path's new delay as queueing), once the pictures held back have shown that the
/// round trip doesn't come down without them.
#[test]
fn the_round_trip_floor_follows_a_slower_path() {
    use super::Floor;
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    // (The round trip, the acknowledgements so far, when; always 150 ms allowed.)
    let update = |f: &mut super::RttFloor, rtt_us: u64, acks: u64, ms: u64| {
        f.update(rtt_us, acks, false, 150_000, at(ms))
    };
    let risen = || {
        let mut f = super::RttFloor::new(t0);
        assert_eq!(update(&mut f, 1_000, 1, 0), Floor::At(1_000));
        // Queueing or a slower path: not told apart yet.
        assert_eq!(update(&mut f, 320_000, 100, 1_000), Floor::At(1_000));
        // The last window's floor still counts.
        assert_eq!(update(&mut f, 320_000, 200, 12_000), Floor::At(1_000));
        f.went(true); // (skipped for the delay)
        // It would rise now: looked into first.
        assert_eq!(update(&mut f, 320_000, 300, 22_000), Floor::Hold);
        assert_eq!(update(&mut f, 320_000, 310, 22_400), Floor::Hold);
        f
    };
    // It stands still with the pictures held back: the path's own.
    let mut f = risen();
    assert_eq!(update(&mut f, 320_000, 330, 22_900), Floor::At(320_000));
    // Lower again: at once.
    assert_eq!(update(&mut f, 2_000, 340, 23_000), Floor::At(2_000));
    // It comes down: it was queueing.
    let mut f = risen();
    assert_eq!(update(&mut f, 200_000, 330, 22_900), Floor::Hold);
    assert_eq!(update(&mut f, 30_000, 350, 23_100), Floor::At(1_000));
    // Nothing else is sent, so nothing was measured: a picture to do it with.
    let mut f = risen();
    assert_eq!(update(&mut f, 320_000, 310, 22_900), Floor::Probe);
    assert_eq!(update(&mut f, 320_000, 310, 23_000), Floor::Hold);
    // No acknowledgements counted yet, as the next picture comes only after the longest hold:
    // that one goes, and the one after it finds them.
    let mut f = risen();
    assert_eq!(update(&mut f, 320_000, 310, 28_000), Floor::Probe);
    assert_eq!(update(&mut f, 320_000, 500, 34_000), Floor::At(320_000));
    // A picture for the first time in a long while: no others can be waiting.
    let mut f = super::RttFloor::new(t0);
    assert_eq!(update(&mut f, 1_000, 1, 0), Floor::At(1_000));
    assert_eq!(update(&mut f, 320_000, 2, 30_000), Floor::At(320_000));
}

/// A path and the media for it, on made-up time (µs).
struct MadeUpPath {
    /// Bytes a second.
    rate: u64,
    /// The round trip with nothing waiting, by the time.
    base: fn(u64) -> u64,
    /// The bytes of a sound message, 50 a second (0: no sound).
    sound: u64,
    /// The bytes of a picture, and how many come a minute.
    picture: u64,
    per_minute: u64,
}

impl MadeUpPath {
    /// One with room for everything, whose round trip is `base`, with sound and pictures.
    fn with_room(base: fn(u64) -> u64) -> MadeUpPath {
        MadeUpPath {
            rate: 6_250_000,
            base,
            sound: 3_750,
            picture: 30_000,
            per_minute: 1_800,
        }
    }
}

/// For each ten seconds of `secs` on the path: how long a packet waited at most (ms), and
/// how many pictures were taken.
fn on_the_path(path: &MadeUpPath, secs: u64) -> Vec<(u64, u32)> {
    const PACKET: u64 = 1200;
    let t0 = Instant::now();
    let mut skipping = super::Skipping::new(t0);
    let mut out = vec![(0u64, 0u32); secs.div_ceil(10) as usize];
    // When the path is free again, and the acknowledgements on their way: when each is
    // there, and the round trip it shows.
    let mut free = 0u64;
    let mut coming = std::collections::VecDeque::<(u64, u64)>::new();
    let (mut smoothed, mut acks) = ((path.base)(0), 0u64);
    let mut pictures = 0u64;
    for ms in 0..secs * 1000 {
        let now = ms * 1000;
        while let Some(&(at, trip)) = coming.front()
            && at <= now
        {
            coming.pop_front();
            acks += 1;
            smoothed = (7 * smoothed + trip) / 8;
        }
        let mut send = |bytes: u64| {
            let packets = bytes.div_ceil(PACKET);
            for n in 1..=packets {
                let len = PACKET.min(bytes - (n - 1) * PACKET);
                free = free.max(now) + len * 1_000_000 / path.rate;
                // Every second packet is acknowledged, and the last.
                if n % 2 == 0 || n == packets {
                    let at = free + (path.base)(now);
                    coming.push_back((at, at - now));
                }
            }
        };
        if ms % 20 == 0 && path.sound > 0 {
            send(path.sound);
        }
        let ten = &mut out[(ms / 10_000) as usize];
        if now >= pictures * 60_000_000 / path.per_minute {
            pictures += 1;
            let at = t0 + Duration::from_micros(now);
            if skipping.takes(smoothed, acks, false, true, 150_000, at) {
                send(path.picture);
                ten.1 += 1;
            }
        }
        ten.0 = ten.0.max(free.saturating_sub(now) / 1000);
    }
    out
}

/// On a link too slow for the pictures the delay stays where the skipping settles. The
/// standing queue was taken for the path's own round trip after a window or two, the
/// skipping stopped, and the delay grew by the same again each time.
#[test]
fn the_delay_stays_bounded_on_a_path_too_slow_for_the_pictures() {
    let base: fn(u64) -> u64 = |_| 10_000;
    let cases = [
        // A little too slow: 6 Mbit/s, for 1.5 of sound and 7.2 of pictures.
        (750_000, 3_750, 30_000, 400, 150),
        // Far too slow: 4 Mbit/s, for 3 of sound and 20 of pictures. (One picture takes
        // 0.7 s here beside the sound.)
        (500_000, 7_700, 83_000, 2_500, 1),
    ];
    for (rate, sound, picture, most_ms, pictures) in cases {
        let path = MadeUpPath {
            rate,
            base,
            sound,
            picture,
            per_minute: 1_800,
        };
        let tens = on_the_path(&path, 180);
        assert!(
            tens.iter().all(|t| t.0 < most_ms && t.1 >= pictures),
            "{rate} bytes/s: (longest wait in ms, pictures taken) of each 10 s: {tens:?}"
        );
    }
}

/// A path that really became slower, with room for everything, gets its new floor: within a few
/// seconds all pictures go again (they all waited for the end of the ten seconds first). With
/// sound to measure it by, and without.
#[test]
fn a_path_that_became_slower_gets_all_its_pictures_again() {
    for (sound, picture) in [(3_750, 30_000), (0, 30_000), (0, 2_000)] {
        let path = MadeUpPath {
            sound,
            picture,
            ..MadeUpPath::with_room(|now| if now < 31_000_000 { 10_000 } else { 400_000 })
        };
        let tens = on_the_path(&path, 100);
        let all = |t: &(u64, u32)| t.1 >= 299;
        assert!(
            tens[..3].iter().all(all) && tens[4..].iter().all(all),
            "sound of {sound}, pictures of {picture} bytes: {tens:?}"
        );
        // (Its delay counts as queueing first. Without sound there is less to measure by.)
        let least = if sound > 0 { 230 } else { 100 };
        assert!(
            (least..290).contains(&tens[3].1),
            "sound of {sound}, pictures of {picture} bytes: {tens:?}"
        );
    }
}

/// A path whose delay rises by less than is allowed loses no picture, also not to find out
/// whether that is queueing. By a little more, a few are skipped, but not for good.
#[test]
fn a_rise_of_the_delay_that_costs_nothing_holds_no_picture() {
    let path = MadeUpPath::with_room(|now| if now < 33_000_000 { 10_000 } else { 105_000 });
    let tens = on_the_path(&path, 120);
    assert!(tens.iter().all(|t| t.1 >= 299), "{tens:?}");
    let path = MadeUpPath::with_room(|now| if now < 33_000_000 { 10_000 } else { 170_000 });
    let tens = on_the_path(&path, 180);
    assert!(tens[4].1 < 295, "some are skipped: {tens:?}");
    assert!(tens[10..].iter().all(|t| t.1 >= 299), "{tens:?}");
}

/// A longer path whose round trip sways by some tens of ms is known for one as soon as
/// another: the pictures aren't held back for seconds.
#[test]
fn a_swaying_round_trip_holds_the_pictures_no_longer() {
    let path = MadeUpPath::with_room(|now| {
        if now < 31_000_000 {
            return 10_000;
        }
        let sway = (now as f64 / 1e6 * std::f64::consts::TAU).sin();
        410_000 + (30_000.0 * (1.0 + sway)) as u64
    });
    let tens = on_the_path(&path, 80);
    assert!(tens[3].1 > 220, "held for over two seconds: {tens:?}");
    assert!(tens[4..].iter().all(|t| t.1 >= 299), "{tens:?}");
}

/// A source with a picture only every few seconds gets a slower path's floor too. (The
/// acknowledgements are looked at with each picture: the longest hold was over before any
/// were counted, and it began again for ever, without a picture.)
#[test]
fn a_picture_every_few_seconds_gets_through_a_path_that_became_slower() {
    let path = MadeUpPath {
        per_minute: 10,
        ..MadeUpPath::with_room(|now| if now < 30_000_000 { 10_000 } else { 410_000 })
    };
    let tens = on_the_path(&path, 120);
    let taken: u32 = tens[7..].iter().map(|t| t.1).sum();
    assert_eq!(taken, 8, "all of the last 50 s: {tens:?}");
}

/// A new picture waits for what the connection holds over its window: half a picture may
/// wait, and none for a second after one was given up; then pictures get more time as well.
#[test]
fn a_new_picture_cuts_off_none_that_is_being_sent() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let set = Duration::from_millis(80);
    let o = super::OnTheWay::default();
    assert!(o.takes(100_000, 15_000, t0), "nothing else there");
    o.add(100_000);
    assert!(!o.takes(100_000, 15_000, t0) && !o.takes(100_000, 50_000, t0));
    assert!(o.takes(100_000, 50_001, t0) && o.takes(100_000, 100_000, t0));
    assert_eq!(o.deadline(set, t0), set);
    o.add(100_000);
    o.gave_up(100_000, at(80));
    assert_eq!((o.given_up(), o.waiting(60_000)), (1, 40_000));
    // (So it stays while none arrives, and for the rest of the second after that.)
    assert!(!o.takes(100_000, 60_000, at(5_000)) && o.takes(100_000, 100_000, at(5_000)));
    assert_eq!(o.deadline(set, at(5_000)), 4 * set);
    o.arrived(100_000);
    o.add(100_000);
    assert!(!o.takes(100_000, 60_000, at(1_000)) && o.takes(100_000, 100_000, at(1_000)));
    assert_eq!(o.deadline(set, at(1_000)), 4 * set);
    assert!(o.takes(100_000, 60_000, at(1_080)));
    assert_eq!(o.deadline(set, at(1_080)), set);
    // However large the window: the connection takes no more than it may hold.
    o.add(4 << 20);
    assert!(!o.takes(100_000, 1 << 30, at(2_000)));
}

/// On a path far too slow for the pictures each one given up gives the next twice the time, up
/// to a most, until one has arrived.
#[test]
fn a_picture_gets_more_time_the_more_were_given_up() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let set = Duration::from_millis(80);
    let o = super::OnTheWay::default();
    let mut now = 0;
    let mut times = Vec::new();
    for _ in 0..7 {
        let time = o.deadline(set, at(now));
        times.push(time.as_millis());
        now += time.as_millis() as u64;
        o.add(100_000);
        o.gave_up(100_000, at(now));
    }
    assert_eq!(times, [80, 320, 640, 1_280, 2_000, 2_000, 2_000]);
    // One that never went changes nothing; one that arrived does.
    o.add(100_000);
    o.not_sent(100_000);
    assert_eq!(o.deadline(set, at(now)), Duration::from_secs(2));
    o.add(100_000);
    o.arrived(100_000);
    assert_eq!(o.deadline(set, at(now)), 4 * set);
    // Four times was too little a moment ago: twice that at once.
    o.add(100_000);
    o.gave_up(100_000, at(now + 320));
    assert_eq!(o.deadline(set, at(now + 320)), 8 * set);
    o.add(100_000);
    o.arrived(100_000);
    assert_eq!(o.deadline(set, at(now + 1_320)), set);
    // A longer time set is never cut short.
    let long = Duration::from_secs(3);
    o.add(100_000);
    o.gave_up(100_000, at(now + 5_000));
    assert_eq!(o.deadline(long, at(now + 5_000)), long);
}

/// Skipping grows with the delay instead of switching on at a line.
#[test]
fn video_is_skipped_in_proportion_to_the_delay() {
    assert_eq!(super::skip_share(100_000, 150_000), 0.0);
    assert_eq!(super::skip_share(150_000, 150_000), 0.0);
    assert!((super::skip_share(205_000, 150_000) - 0.3667).abs() < 0.001);
    assert_eq!(super::skip_share(300_000, 150_000), 1.0);
    assert_eq!(super::skip_share(3_500_000, 150_000), 1.0);
}

#[test]
fn modes_follow_the_credentials_both_sides_have() {
    let site_a = SecureConfig::new("St Mark's AV team").unwrap();
    let site_b = SecureConfig::new("another site").unwrap();
    let mut strict = SecureConfig::new("St Mark's AV team").unwrap();
    strict.require = true;
    let cases: [(Option<&SecureConfig>, Option<&SecureConfig>, Option<&str>); 5] = [
        (None, None, Some("open")),
        (Some(&site_a), Some(&site_a), Some("s1")),
        (Some(&site_a), Some(&site_b), Some("open")),
        (Some(&site_a), None, Some("open")),
        (Some(&strict), None, None), // requires encryption: nothing in common
    ];
    for (srv, cli, want) in cases {
        let (s, rx) = server(srv.cloned());
        let r = dial(s.port(), cli, sink().0);
        match want {
            Some(m) => {
                let mut c = r.unwrap_or_else(|e| panic!("{m}: {e}"));
                assert_eq!(c.mode.name(), m);
                // A QUIC stream becomes visible to the peer with its first bytes (a
                // receiver sends ndi_version at once).
                c.control.write_all(b"x").unwrap();
                let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
                assert_eq!(a.mode.name(), m);
                assert_eq!(a.peer_fingerprint.len(), 64);
                assert_eq!(c.peer_fingerprint.len(), 64);
            }
            None => {
                // No mode in common is a reason to fall back, not an attack.
                let e = r.err().expect("expected no common mode");
                assert_ne!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
            }
        }
    }
}

#[test]
fn control_and_media_flow() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let mut c = dial(s.port(), None, snk).unwrap();
    c.control.write_all(b"hello sender").unwrap();
    let mut a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let mut b = [0u8; 12];
    a.control.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"hello sender");
    a.control.write_all(b"hello receiver").unwrap();
    let mut b = [0u8; 14];
    c.control.read_exact(&mut b).unwrap();
    assert_eq!(&b, b"hello receiver");

    let media = a.conn.media(false);
    let video = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
    let audio = Frame::text(crate::frame::kind::AUDIO, 0, "<a/>");
    assert!(media.send(true, video.encode()));
    assert!(media.send(false, audio.encode()));
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while got.lock_ok().len() < 2 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let g = got.lock_ok();
    assert!(
        g.iter()
            .any(|(k, f)| *k == MediaKind::Video && f.payload == video.payload)
    );
    assert!(
        g.iter()
            .any(|(k, f)| *k == MediaKind::Audio && f.payload == audio.payload)
    );
    drop(g);

    // The sender ends the session: the receiver's control stream sees the end.
    drop(a.control);
    c.control
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert_eq!(c.control.read(&mut [0u8; 8]).unwrap(), 0);
}

#[test]
fn key_memory_reports_a_changed_key_and_keeps_it() {
    let dir = idn_common::testing::TempDir::new("link-keys");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(!m.check("HOST (Program)", "aa"));
    assert!(!m.check("host (program)", "aa"), "same key, any case");
    assert!(m.check("HOST (Program)", "bb"), "changed");
    assert!(
        !m.check("HOST (Program)", "bb"),
        "the new key is remembered"
    );
    m.flush();
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(
        again.check("HOST (Program)", "cc"),
        "remembered across restarts"
    );
    again.forget("HOST (Program)");
    assert!(!again.check("HOST (Program)", "dd"));
    // A memory dropped writes what was not written yet.
    drop(again);
    let third = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(third.check("HOST (Program)", "ee"), "kept at the drop");
}

/// A file that can't be read (a folder where it is) isn't written over; once it can be, its
/// keys are joined with those seen meanwhile, which are the newer.
#[cfg(unix)]
#[test]
fn keys_that_cant_be_read_are_joined_later() {
    use std::os::unix::fs::symlink;
    let dir = idn_common::testing::TempDir::new("link-keys-unread");
    let p = dir.join("peers.tsv");
    // (A link to a folder, then put on the file in one step: the writer, which tries
    // again by itself, never finds the name missing between the two and writes it new.)
    let (folder, file, next) = (dir.join("folder"), dir.join("file"), dir.join("next"));
    std::fs::create_dir(&folder).unwrap();
    symlink(&folder, &p).unwrap();
    let m = KeyMemory::with_file(p.clone());
    assert!(!m.check("HOST (A)", "a2"));
    m.flush();
    assert!(p.is_dir());
    std::fs::write(&file, "a1\thost (a)\nb1\thost (b)\n").unwrap();
    symlink(&file, &next).unwrap();
    std::fs::rename(&next, &p).unwrap();
    m.flush();
    assert!(!m.check("HOST (A)", "a2"));
    assert!(m.check("HOST (B)", "b2"), "remembered from the file");
    drop(m);
    let again = KeyMemory::with_file(p);
    assert!(!again.check("HOST (A)", "a2"));
    assert!(!again.check("HOST (B)", "b2"));
}

/// A key checked as a receiver connects never waits for the disk (found 2026-12-10: the
/// whole file was written and synced on the session's thread, over a second on a busy
/// disk): with the file's write held up, checks still answer at once, and the file
/// catches up afterwards.
#[test]
fn a_key_check_does_not_wait_for_the_disk() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("link-keys-slow");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    // The disk "busy": the write's turn held.
    let held = m.saved.lock_ok();
    let t = std::time::Instant::now();
    for i in 0..50 {
        assert!(!m.check(&format!("HOST (P{i})"), "aa"));
    }
    assert!(m.check("HOST (P0)", "bb"));
    assert!(
        t.elapsed() < std::time::Duration::from_millis(500),
        "checks waited {:?}",
        t.elapsed()
    );
    assert!(!dir.join("peers.tsv").exists(), "nothing written yet");
    drop(held);
    m.flush();
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(!again.check("HOST (P0)", "bb"));
    assert!(again.check("HOST (P49)", "cc"));
}

/// A receiver that names itself anew many times over (`ndi_identify`) starts one writer,
/// not a thread a name (found 2026-12-11): a burst while the disk is busy is written once
/// or twice, and the file ends with the newest keys without a flush.
#[test]
fn a_burst_of_key_changes_is_written_a_few_times_by_one_writer() {
    use idn_common::sync::LockOk as _;
    let dir = idn_common::testing::TempDir::new("link-keys-burst");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    let held = m.saved.lock_ok();
    for i in 0..300 {
        m.check(&format!("HOST (P{i})"), "aa");
        m.check("HOST (Program)", &format!("k{i}"));
    }
    assert!(m.keys.lock_ok().writing, "one writer on its way");
    drop(held);
    let t = std::time::Instant::now();
    while m.keys.lock_ok().writing {
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "the writer never ended"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let writes = m.keys.lock_ok().writes;
    assert!((1..=2).contains(&writes), "{writes} writes");
    // Read back while `m` lives (a drop would write what was missing).
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    assert!(!again.check("HOST (Program)", "k299"), "the newest key");
    assert!(!again.check("HOST (P299)", "aa"));
    assert!(!again.check("HOST (P0)", "aa"));
}

/// The names kept are bounded: the one seen longest ago goes, also across a restart.
#[test]
fn key_memory_keeps_the_names_seen_last() {
    let dir = idn_common::testing::TempDir::new("link-keys-bound");
    let m = KeyMemory::with_file(dir.join("peers.tsv"));
    for i in 0..MAX_PEERS {
        m.check(&format!("P{i}"), "aa");
    }
    // P0 seen again: P1 is now the oldest.
    assert!(!m.check("P0", "aa"));
    m.check("new", "aa");
    assert!(m.check("P0", "bb"), "kept");
    // (Back as a new name, P1 drops P2 in turn.)
    assert!(!m.check("P1", "bb"), "dropped for the new name");
    m.flush();
    // After a restart the oldest is still P3 (the file is kept oldest first).
    let again = KeyMemory::with_file(dir.join("peers.tsv"));
    again.check("newer", "aa");
    assert!(again.check("P4", "cc"), "kept");
    assert!(again.check("P1", "cc"), "kept");
    assert!(again.check("P0", "cc"), "kept");
    assert!(!again.check("P3", "cc"), "dropped after the restart");
}

#[test]
fn link_is_added_to_the_announcement() {
    let v = r#"<ndi_version text="3" x_idn_ext="resume/1 stats/1"/>"#;
    assert_eq!(
        announce(v),
        r#"<ndi_version text="3" x_idn_ext="resume/1 stats/1 link/1"/>"#
    );
    assert_eq!(announce(&announce(v)), announce(v));
    assert!(offered("resume/1 link/1") && !offered("resume/1 link/2"));
}

#[test]
fn per_frame_streams_abandon_a_late_frame_and_deliver_the_rest() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let mut c = dial(s.port(), None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(true);
    let frame = |n: u8, size: usize| {
        let mut f = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
        f.payload = vec![n; size];
        f.encode()
    };
    // 1 ms is far too short for 4 MB: abandoned, never delivered.
    media.set_deadline(Duration::from_millis(1));
    assert!(media.send(true, frame(1, 4 << 20)));
    std::thread::sleep(Duration::from_millis(200));
    // Then normal frames with a normal deadline.
    media.set_deadline(Duration::from_millis(500));
    for n in 2..6 {
        assert!(media.send(true, frame(n, 1000)));
        std::thread::sleep(Duration::from_millis(20));
    }
    let end = std::time::Instant::now() + Duration::from_secs(3);
    while got.lock_ok().len() < 4 && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let g = got.lock_ok();
    let firsts: Vec<u8> = g.iter().map(|(_, f)| f.payload[0]).collect();
    // (On loopback the 4 MB frame now and then crosses within its deadline: then it is
    // delivered, first, and nothing is abandoned. Either way the rest come in order.)
    let (want, abandoned): (&[u8], u64) = if firsts.first() == Some(&1) {
        (&[1, 2, 3, 4, 5], 0)
    } else {
        (&[2, 3, 4, 5], 1)
    };
    assert_eq!(
        firsts, want,
        "the late frame never arrives (or comes in time, first), the others in order"
    );
    assert_eq!(media.abandoned(), abandoned);
}

/// With a stream for each picture, a long path with room to spare takes every large picture
/// once the connection has found out how much it holds. (Held to two of them until the
/// receiver had acknowledged them, every third was skipped for good: six are on their way at
/// a time here.)
#[test]
fn large_pictures_are_not_skipped_for_the_length_of_the_path() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let port = crate::carrier::testing::long_relay_from(s.port(), Duration::from_millis(200));
    let mut c = dial(port, None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(true);
    let frame = {
        let mut f = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
        f.payload = vec![1; 150_000];
        f.encode()
    };
    let (start, mut n, mut in_a_row) = (Instant::now(), 0, 0);
    while in_a_row < 45 && start.elapsed() < Duration::from_secs(20) {
        n += 1;
        in_a_row = if media.send(true, frame.clone()) {
            in_a_row + 1
        } else {
            0
        };
        let due = start + Duration::from_millis(33) * n;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    assert_eq!(in_a_row, 45, "pictures in a row taken, of {n}");
    assert!(got.lock_ok().len() > 10, "they arrive");
}

/// With a stream for each picture, a path slower than the pictures with a short queue, which
/// drops what is too much, still shows some. (The connection took each at once and sent the
/// newest first: every picture was cut off by the next and given up, and none arrived.)
#[test]
fn pictures_get_through_a_slow_path_with_a_short_queue() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let port = crate::carrier::testing::short_queue_relay_from(
        s.port(),
        10_000_000,
        Duration::from_millis(10),
        Duration::from_millis(20),
    );
    let mut c = dial(port, None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(true);
    media.set_deadline(Duration::from_millis(80));
    let frame = {
        let mut f = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
        f.payload = vec![1; 83_000];
        f.encode()
    };
    // 20 Mbit/s of them.
    let start = Instant::now();
    for n in 1..=240u32 {
        media.send(true, frame.clone());
        let due = start + Duration::from_secs(1) * n / 30;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    let arrived = got.lock_ok().len();
    let given_up = media.abandoned();
    assert!(
        arrived >= 16,
        "{arrived} arrived in 8 s, {given_up} given up"
    );
}

/// A relay both ways between a link client and the server at `port` until `end`: the
/// port the client dials, and the count of the server's Retry packets.
fn counting_relay(port: u16, end: Instant) -> (u16, std::thread::JoinHandle<usize>) {
    let front = UdpSocket::bind("127.0.0.1:0").unwrap();
    let back = UdpSocket::bind("127.0.0.1:0").unwrap();
    back.connect(("127.0.0.1", port)).unwrap();
    for s in [&front, &back] {
        s.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
    }
    let relay_port = front.local_addr().unwrap().port();
    let relay = std::thread::spawn(move || {
        let (mut client, mut retries) = (None, 0);
        let mut buf = vec![0u8; 65536];
        while Instant::now() < end {
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                client = Some(from);
                let _ = back.send(&buf[..n]);
            }
            while let Ok(n) = back.recv(&mut buf) {
                retries += usize::from(is_retry(&buf[..n]));
                if let Some(to) = client {
                    let _ = front.send_to(&buf[..n], to);
                }
            }
        }
        retries
    });
    (relay_port, relay)
}

/// With half the handshake places held by addresses that never answer (forged first
/// packets), more of them get a Retry and take no place: a real receiver proves its
/// address and still connects (they filled every place for the 10 s of
/// a handshake, and real receivers were refused).
#[test]
fn forged_first_packets_take_no_place_under_pressure() {
    let (s, rx) = server(None);
    let end = Instant::now() + Duration::from_secs(6);
    // More than all the places: without the proof, none would be left.
    let forgers: Vec<_> = stalling_relays(
        s.port(),
        Ipv4Addr::LOCALHOST,
        false,
        MAX_HANDSHAKES + 8,
        end,
    )
    .into_iter()
    .map(|port| {
        std::thread::spawn(move || {
            assert!(dial(port, None, sink().0).is_err(), "no answer reaches it");
        })
    })
    .collect();
    // Their first packets are in.
    std::thread::sleep(Duration::from_millis(500));
    let (port, relay) = counting_relay(s.port(), Instant::now() + Duration::from_secs(4));
    let mut c = dial(port, None, sink().0).expect("a real receiver connects");
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(a.mode.name(), "open");
    assert!(relay.join().unwrap() >= 1, "it proved its address first");
    for f in forgers {
        f.join().unwrap();
    }
}

/// One host with a few addresses answers every Retry and leaves its handshakes unfinished,
/// more of them than there are places: another machine's receiver still gets the link.
/// (Each address had no limit, and nobody made room.)
#[cfg(target_os = "linux")] // All of 127.0.0.0/8 is this machine's.
#[test]
fn unfinished_handshakes_of_one_host_keep_no_receiver_out() {
    let (s, rx) = server(None);
    let end = Instant::now() + Duration::from_secs(6);
    let stalled: Vec<_> = (2..4u8)
        .flat_map(|i| {
            let from = Ipv4Addr::new(127, 0, 0, i);
            stalling_relays(s.port(), from, true, HANDSHAKES_PER_ADDRESS + 4, end)
        })
        .map(|port| {
            std::thread::spawn(move || {
                assert!(dial(port, None, sink().0).is_err(), "it never finishes");
            })
        })
        .collect();
    assert!(stalled.len() > MAX_HANDSHAKES);
    std::thread::sleep(Duration::from_millis(1000));
    let mut c = dial(s.port(), None, sink().0).expect("a real receiver connects");
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(a.mode.name(), "open");
    for t in stalled {
        t.join().unwrap();
    }
}

/// Without pressure a receiver gets no Retry: connecting takes no extra round trip.
#[test]
fn without_pressure_a_link_needs_no_retry() {
    let (s, rx) = server(None);
    let (port, relay) = counting_relay(s.port(), Instant::now() + Duration::from_secs(2));
    let mut c = dial(port, None, sink().0).expect("connects");
    c.control.write_all(b"x").unwrap();
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(relay.join().unwrap(), 0, "no Retry");
}

/// Per-frame streams are opened in frame order (§E.13.2), also while frames wait for
/// stream credit (32 streams open at most): opened by each frame's own task, they got their
/// numbers in any order when credit came back, and the receiver, which takes the higher
/// number as the newer frame, showed older frames after newer ones.
#[test]
fn per_frame_streams_keep_frame_order_when_stream_credit_runs_out() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let mut c = dial(s.port(), None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(true);
    media.set_deadline(Duration::from_secs(2));
    let frame = |n: u16| {
        let mut f = Frame::text(crate::frame::kind::VIDEO, 0, "<v/>");
        f.payload = n.to_be_bytes().repeat(500);
        f.encode()
    };
    // Far more frames at once than streams may be open; those that don't fit wait.
    let mut sent = 0;
    for n in 0..400u16 {
        while !media.send(true, frame(n)) {
            std::thread::sleep(Duration::from_millis(1));
        }
        sent += 1;
    }
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = got.lock_ok().len();
        if now == seen || std::time::Instant::now() > end {
            break;
        }
        seen = now;
    }
    let order: Vec<u16> = got
        .lock_ok()
        .iter()
        .map(|(_, f)| u16::from_be_bytes([f.payload[0], f.payload[1]]))
        .collect();
    // (A frame that completes after a newer one is dropped as late, not shown: of 400
    // sent at once on 32 streams, most are.)
    assert!(order.len() >= 10, "{} of {sent} delivered", order.len());
    assert!(
        order.windows(2).all(|w| w[0] < w[1]),
        "out of frame order: {order:?}"
    );
}

/// On a path far too slow for the pictures, the sound still arrives whole: the pictures
/// leave it the room it needs.
#[test]
fn sound_stays_whole_on_a_path_too_slow_for_the_pictures() {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    // The sender's media goes from the server to the client: the relay is slow that way.
    let port = crate::carrier::testing::slow_relay_from(s.port(), 6_000_000);
    let mut c = dial(port, None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(false);
    crate::carrier::testing::sound_stays_whole(
        |is_video, m| media.send(is_video, m),
        |pictures| {
            let want = if pictures {
                MediaKind::Video
            } else {
                MediaKind::Audio
            };
            got.lock_ok().iter().filter(|(k, _)| *k == want).count()
        },
    );
}

fn lateness_over_the_link(per_frame: bool) -> Vec<Duration> {
    let (s, rx) = server(None);
    let (snk, got) = sink();
    let port = crate::carrier::testing::slow_relay_holding(
        s.port(),
        4_000_000,
        false,
        Duration::from_millis(600),
    );
    let mut c = dial(port, None, snk).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let media = a.conn.media(per_frame);
    crate::carrier::testing::sound_lateness(
        15,
        |is_video, m| media.send(is_video, m),
        |pictures| {
            let want = if pictures {
                MediaKind::Video
            } else {
                MediaKind::Audio
            };
            got.lock_ok().iter().filter(|(k, _)| *k == want).count()
        },
    )
}

/// On a path too slow for the pictures, with a deep queue, the sound is whole and in time.
#[test]
fn sound_is_in_time_on_a_path_too_slow_for_the_pictures() {
    for per_frame in [false, true] {
        let late = lateness_over_the_link(per_frame);
        let carrier = format!("the link (a stream for each picture: {per_frame})");
        crate::carrier::testing::assert_in_time(&carrier, 15, &late);
    }
}

/// §E.11.4: the modes' names on the wire.
#[test]
fn a_links_offers_are_the_spec_s() {
    let offers = |secure: Option<&SecureConfig>| -> Vec<String> {
        Local::new(&LinkConfig::ephemeral(), secure)
            .offers
            .iter()
            .map(|(_, a)| String::from_utf8(a.clone()).unwrap())
            .collect()
    };
    assert_eq!(offers(None), ["idn-link/1"]);
    let key = SiteKey::from_psk(&[7; 32]).unwrap();
    let id = key.key_id.clone();
    assert_eq!(id.len(), 16);
    let mut secure = SecureConfig {
        key: Some(key),
        ..SecureConfig::new("replaced passphrase").unwrap()
    };
    assert_eq!(
        offers(Some(&secure)),
        [format!("idn-link/1;s1={id}"), "idn-link/1".into()]
    );
    secure.require = true;
    assert_eq!(offers(Some(&secure)), [format!("idn-link/1;s1={id}")]);
}

/// The key id of a passphrase is sent in plain text. Someone who knows only that, and shows
/// a certificate of its own, gets no session in the passphrase's name, from neither side:
/// the certificate must be the one of the mode agreed on.
#[test]
fn a_certificate_that_doesnt_fit_the_mode_is_refused() {
    #[derive(Debug)]
    struct Own(KeyFile);
    impl crate::trust::pki::RemoteSigner for Own {
        fn sign(&self, _: &str, message: &[u8]) -> io::Result<Vec<u8>> {
            self.0.sign(message)
        }
    }
    let victim = SecureConfig::new("St Mark's AV team").unwrap();
    let key_id = victim.key.as_ref().unwrap().key_id.clone();
    let key = KeyFile::generate().unwrap();
    let cert = Identity::from_key(key.clone()).unwrap().cert_der().to_vec();
    let mut attacker = victim.clone();
    attacker.key = Some(SiteKey::remote(&key_id, cert, Arc::new(Own(key))).unwrap());
    // It comes as a receiver.
    let (s, rx) = server(Some(victim.clone()));
    let came = dial(s.port(), Some(&attacker), sink().0).map(|mut c| {
        let _ = c.control.write_all(b"x");
        c
    });
    if let Ok(a) = rx.recv_timeout(Duration::from_secs(2)) {
        panic!("taken in mode {}", a.mode.name());
    }
    drop(came);
    // It answers as a source.
    let (s, _rx) = server(Some(attacker));
    let e = dial(s.port(), Some(&victim), sink().0)
        .err()
        .expect("taken as a source of the site");
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    // The same two, both with the passphrase.
    let (s, rx) = server(Some(victim.clone()));
    let mut c = dial(s.port(), Some(&victim), sink().0).unwrap();
    c.control.write_all(b"x").unwrap();
    let a = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!((a.mode.name(), c.mode.name()), ("s1", "s1"));
}
