use super::*;

/// A stream's extreme times (anyone may call an SRT listener) neither overflow nor
/// stamp far from now.
#[test]
fn extreme_stream_times_dont_overflow() {
    let mut c = StreamClock::default();
    let now = idn_open_protocol::api::timestamp_now();
    for (pts, tb) in [
        (i64::MAX, (i32::MAX, 1)),
        (i64::MIN, (i32::MAX, 1)),
        (i64::MAX, (1, 0)),
        (0, (-5, -7)),
        (1, (1, 90_000)),
    ] {
        let t = c.stamp(Some(pts), tb);
        assert!((t - now).abs() < 50_000_000, "{pts} {tb:?}: {t}");
    }
}

/// The least of the last 10 s, a stretch of 1 s at a time: late values don't move
/// it, old ones are forgotten, and it stays small whatever times it is given.
#[test]
fn the_earliest_arrivals_are_the_least_of_the_last_ten_seconds() {
    let mut e = Earliest::default();
    assert_eq!(e.least(), None);
    e.note(0, 1_000);
    e.note(5_000_000, 4_000_000); // 400 ms late
    assert_eq!(e.least(), Some(1_000));
    e.note(15_000_000, 900);
    assert_eq!(e.least(), Some(900));
    // 10.5 s on: the first second forgotten, 1.5 s's still counted.
    e.note(105_000_000, 2_000);
    assert_eq!(e.least(), Some(900));
    e.note(116_000_000, 3_000);
    assert_eq!(e.least(), Some(2_000));
    // Times going back (a clock stepping): still a few stretches only.
    for k in 0..1000 {
        e.note(50_000_000 - k * 20_000_000, k);
    }
    assert!(e.buckets.len() <= Earliest::MAX, "{}", e.buckets.len());
}

#[test]
fn the_line_moves_at_most_500_ppm() {
    let s = 10_000_000; // 1 s
    assert_eq!(slewed_toward(0, 1_000_000, s), 5_000);
    assert_eq!(slewed_toward(0, -1_000_000, s), -5_000);
    assert_eq!(slewed_toward(0, 100, s), 100);
    assert_eq!(slewed_toward(7, 1_000_000, 0), 7);
    assert_eq!(slewed_toward(i64::MAX - 1, i64::MAX, i64::MAX), i64::MAX);
}

/// A sender 300 ppm off this machine (fast or slow), its packets 5 ms on the way and
/// every 7 s held 400 ms and let through at once, for an hour, its first in such a
/// burst: the stamps of packets on time keep within a few ms of their arrival (by the
/// first anchor alone, they ran over a second off), and never go back.
#[test]
fn a_drifting_sender_is_followed_within_its_jitter() {
    let start = 17_650_000_000_000_000i64;
    for ppm in [300i64, -300, 0] {
        let mut c = StreamClock::default();
        let (mut early, mut late) = (0i64, 0i64);
        let mut prev: Option<i64> = None;
        let mut first_base = None;
        for k in 0..180_000i64 {
            let sent = k * 200_000; // 20 ms apart, 100 ns units
            let stream = sent + sent * ppm / 1_000_000;
            let pts = stream * 9 / 1000; // 90 kHz
            let burst = sent % 70_000_000 < 4_000_000;
            let arrive = if burst {
                sent - sent % 70_000_000 + 4_000_000
            } else {
                sent
            } + 50_000;
            let now = start + arrive;
            let stamp = c.stamp_at(Some(pts), (1, 90_000), now);
            let base = c.base.map(|b| b.0);
            assert_eq!(*first_base.get_or_insert(base), base, "never started over");
            // After the first burst: within the snap of the arrivals, and rising.
            if burst || sent < 100_000_000 {
                continue;
            }
            let lateness = now - stamp;
            assert!(lateness.abs() < 550_000, "{ppm} ppm at {k}: {lateness}");
            if let Some(p) = prev {
                assert!(stamp > p, "{ppm} ppm: back at {k}: {p} {stamp}");
            }
            prev = Some(stamp);
            // Once the line has slewed onto the arrivals (the first burst left it
            // up to 50 ms off; at 0.2 ms a second at worst).
            if sent >= 3_000_000_000 {
                early = early.min(lateness);
                late = late.max(lateness);
            }
        }
        assert!(
            early > -50_000 && late < 200_000,
            "{ppm} ppm: on time arrives {early}..{late} (100 ns) after its stamp"
        );
    }
}

/// A jump in the stream's time (a restart) starts the line over at once: that
/// packet is stamped with its arrival.
#[test]
fn a_jump_in_the_streams_time_starts_over() {
    let start = 17_650_000_000_000_000i64;
    let mut c = StreamClock::default();
    for k in 0..100i64 {
        c.stamp_at(Some(k * 3_600), (1, 90_000), start + k * 400_000);
    }
    let now = start + 100 * 400_000;
    assert_eq!(c.stamp_at(Some(90_000 * 3_600), (1, 90_000), now), now);
    let next = c.stamp_at(Some(90_000 * 3_600 + 3_600), (1, 90_000), now + 400_000);
    assert!((next - now - 400_000).abs() < 1_000, "{}", next - now);
}
