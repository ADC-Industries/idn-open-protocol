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

/// A picture with its chroma rows in pairs (as a 4:2:0 source's look in 4:2:2) and
/// structure across, for the program feed's tests.
fn chroma_test_frame(w: usize, h: usize) -> Frame {
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    for r in 0..h {
        for x in 0..cw {
            f.cb[r * cw + x] = (16 + (x * 7 + r * 3) % 200) as u8;
            f.cr[r * cw + x] = (240 - (x + r * 5) % 200) as u8;
        }
    }
    f
}

/// A program composed in 4:2:0 to an output that takes 4:2:0 (§S.2a): its planes go as
/// they are, moved, half the chroma rows, with no step down or up.
#[test]
fn a_420_program_passes_to_a_420_output_as_it_is() {
    use crate::frame::Sampling;
    let (w, h) = (64, 35);
    let f = chroma_test_frame(w, h).into_420();
    let (cb_at, cb) = (f.cb.as_ptr(), f.cb.clone());
    let mut pool = Vec::new();
    let mut shared = None;
    let (planes, sent) = program_planes(Composed::Owned(f), Sampling::S420, &mut pool, &mut shared);
    assert_eq!(sent, Sampling::S420);
    assert_eq!((planes[1].width, planes[1].height), (32, 18));
    assert_eq!(
        planes[1].data.as_ptr(),
        cb_at,
        "moved, not copied or converted"
    );
    assert_eq!(planes[1].data, cb);
    assert_eq!(planes[0].data.len(), w * h);
    // The frame sent as 4:2:0 SpeedHQ's layout.
    let mut pf = planar(planes, w, h);
    pf.layout = sent.fourcc();
    assert_eq!(pf.layout, Fourcc::Shq0);
}

/// A program composed in 4:2:0 to an output that needs 4:2:2 (SpeedHQ receivers): one
/// up-conversion, each chroma row twice; a 4:2:2 composite (the CPU path) to a 4:2:0
/// output: averaged down once, as the encoders would.
#[test]
fn the_program_feed_converts_once_to_what_its_output_takes() {
    use crate::frame::Sampling;
    let (w, h) = (64, 36);
    let full = chroma_test_frame(w, h);
    let small = full.clone().into_420();
    let (mut pool, mut shared) = (Vec::new(), None);
    let (planes, sent) = program_planes(
        Composed::Owned(small.clone()),
        Sampling::S422,
        &mut pool,
        &mut shared,
    );
    assert_eq!(sent, Sampling::S422);
    assert_eq!((planes[1].width, planes[1].height), (32, h));
    let cw = 32;
    for r in 0..h {
        assert_eq!(
            &planes[2].data[r * cw..][..cw],
            &small.cr[(r / 2) * cw..][..cw],
            "row {r} from 4:2:0 row {}",
            r / 2
        );
    }
    let (planes, sent) = program_planes(
        Composed::Owned(full.clone()),
        Sampling::S420,
        &mut pool,
        &mut shared,
    );
    assert_eq!(sent, Sampling::S420);
    assert_eq!(planes[1].data, small.cb);
    assert_eq!(planes[2].data, small.cr);
    // A 4:2:2 program to a 4:2:2 output: as it is.
    let (planes, sent) = program_planes(
        Composed::Owned(full.clone()),
        Sampling::S422,
        &mut pool,
        &mut shared,
    );
    assert_eq!(sent, Sampling::S422);
    assert_eq!(planes[1].data, full.cb);
}

/// The program bus's own picture (shared, not composed) in 4:2:0: converted once per
/// picture and chroma, then the same planes while it is shown; a change of chroma makes
/// them again. A frame with no samples here (left on the GPU) goes in its own chroma.
#[test]
fn a_shared_program_picture_is_converted_once_per_chroma() {
    use crate::frame::Sampling;
    let (w, h) = (64, 36);
    let pic = Arc::new(chroma_test_frame(w, h));
    let (mut pool, mut shared) = (Vec::new(), None);
    let mut get =
        |want| program_planes(Composed::Shared(pic.clone()), want, &mut pool, &mut shared);
    let (a, sa) = get(Sampling::S420);
    let (b, sb) = get(Sampling::S420);
    assert_eq!((sa, sb), (Sampling::S420, Sampling::S420));
    assert!(Arc::ptr_eq(&a, &b), "made once");
    assert_eq!(a[1].height, 18);
    let (c, sc) = get(Sampling::S422);
    assert_eq!(sc, Sampling::S422);
    assert!(!Arc::ptr_eq(&a, &c));
    assert_eq!(c[1].height, h);
    // Sizes only (read from the GPU when sent): not converted.
    let mut sizes = Frame::black(w, h).into_420();
    (sizes.y, sizes.cb, sizes.cr) = (Vec::new(), Vec::new(), Vec::new());
    let (mut pool, mut shared) = (Vec::new(), None);
    let (p, s) = program_planes(
        Composed::Owned(sizes),
        Sampling::S422,
        &mut pool,
        &mut shared,
    );
    assert_eq!(s, Sampling::S420);
    assert_eq!((p[1].height, p[1].data.len()), (18, 0));
}

/// The program goes out 4:2:0 (§S.2a) only composed so, not HDR, with no receiver on it:
/// any receiver (multicast ones keep their sessions; encrypted multicast members asked as
/// well) makes it 4:2:2; streams, recordings and GPU encoders alone take it as it is (they
/// aren't asked about at all).
#[test]
fn the_program_goes_out_420_only_with_no_receiver() {
    use crate::frame::Sampling;
    let none = || 0;
    assert!(takes_420(Sampling::S420, false, 0, none));
    assert!(!takes_420(Sampling::S422, false, 0, none));
    assert!(!takes_420(Sampling::S420, true, 0, none));
    assert!(!takes_420(Sampling::S420, false, 1, none));
    assert!(
        !takes_420(Sampling::S420, false, 0, || 2),
        "on encrypted multicast"
    );
    // Not asked for the multicast count when it can't change the answer.
    assert!(!takes_420(Sampling::S422, false, 0, || unreachable!()));
}

/// The GPU compositor's output for the mode and the feed (§S.2a): 4:2:0 written as it is
/// only for an output that takes it (and not straight into shared memory); else 4:2:2,
/// from 4:2:0 in the same pass.
#[cfg(feature = "gpu")]
#[test]
fn the_gpu_writes_420_only_for_a_420_feed() {
    use crate::frame::Sampling;
    use crate::gpu::OutChroma;
    assert_eq!(
        out_chroma_of((Sampling::S422, false), false),
        OutChroma::S422
    );
    assert_eq!(
        out_chroma_of((Sampling::S420, true), false),
        OutChroma::S420
    );
    assert_eq!(
        out_chroma_of((Sampling::S420, false), false),
        OutChroma::S420As422
    );
    assert_eq!(
        out_chroma_of((Sampling::S420, true), true),
        OutChroma::S420As422
    );
}
