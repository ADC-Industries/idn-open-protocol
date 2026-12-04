//! The engine's unit tests: virtual shots' moves between reachable views.

use super::*;

/// A move between views the zoom can't reach moves from the first moment to the last:
/// x 0.2 → 0.8 at zoom 2 runs 0.25 → 0.75, its middle halfway.
#[test]
fn a_virtual_move_runs_between_reachable_views() {
    let (from, to) = (
        View {
            x: 0.2,
            y: 0.5,
            zoom: 2.0,
        },
        View {
            x: 0.8,
            y: 0.5,
            zoom: 2.0,
        },
    );
    let at = |t: f32| {
        ViewRun {
            from,
            to,
            start: Instant::now()
                .checked_sub(Duration::from_secs_f32(t))
                .unwrap_or_else(Instant::now),
            secs: 2.0,
        }
        .now_on(3840, 2160, 1920, 1080, Instant::now())
        .x
    };
    let start = Instant::now();
    let p = Duration::from_millis(33);
    for ms in [0u64, 10, 16, 17, 30, 49, 50, 1000] {
        let now = start + Duration::from_millis(ms);
        for lead in [p / 2, p * 3 / 2] {
            let (due, wake) = next_frame(Some((start, p)), p, lead, now);
            assert!(
                wake >= now && wake <= now + p,
                "made within a period, at {ms} ms"
            );
            assert_eq!((due - start).as_nanos() % p.as_nanos(), 0, "on a frame");
            assert_eq!(due - wake, lead);
        }
    }
    assert!((at(0.0) - 0.25).abs() < 1e-3);
    assert!(at(0.2) > 0.25 + 1e-3, "it moves at once");
    assert!((at(1.0) - 0.5).abs() < 1e-3);
    assert!((at(2.0) - 0.75).abs() < 1e-3);
}

/// An until timer counts to the next time its time of day comes round: one passed today
/// counts to tomorrow's, not ending at once (wide run 2026-12-03); it is at its end for a
/// few seconds as the time comes; "until 00:00" counts to midnight.
#[test]
fn an_until_timer_counts_to_the_next_time_its_time_comes() {
    let timer = |hour, minute| Timer {
        mode: TimerMode::Until { hour, minute },
        since: None,
        banked: Duration::ZERO,
        ended: false,
    };
    let at = |hour, minute, second| crate::clock::LocalTime {
        year: 2026,
        month: 12,
        day: 3,
        hour,
        minute,
        second,
        weekday: 4,
    };
    let t = timer(10, 30);
    assert_eq!(t.value(&at(10, 0, 0)), (1800, false));
    assert_eq!(t.value(&at(10, 30, 0)), (0, true));
    assert_eq!(t.value(&at(10, 30, 2)), (0, true));
    assert_eq!(t.value(&at(10, 31, 0)), (24 * 3600 - 60, false));
    assert_eq!(t.value(&at(23, 0, 0)), (11 * 3600 + 1800, false));
    let midnight = timer(0, 0);
    assert_eq!(midnight.value(&at(23, 59, 0)), (60, false));
    assert_eq!(midnight.value(&at(0, 0, 1)), (0, true));
    assert_eq!(midnight.value(&at(12, 0, 0)), (12 * 3600, false));
}
