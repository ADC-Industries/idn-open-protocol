//! Tests of outputs: panicking frames, names, and timecodes.

use super::output_start::check_name;
use super::*;
use std::time::Duration;

#[test]
fn a_frame_that_panics_is_dropped_and_the_output_keeps_running() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Panic")).unwrap();
    // Bypasses send()'s checks: a buffer far too small for its size, so the
    // conversion panics on the worker thread.
    let bad = VideoFrame::rgba(64, 64, vec![0u8; 16].into(), AlphaMode::Opaque);
    *out.shared.slot.lock_ok() = Some((bad, 0));
    out.shared.ready.notify_one();
    let taken = |out: &Output| {
        let end = Instant::now() + std::time::Duration::from_secs(5);
        while out.shared.slot.lock_ok().is_some() && Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        out.shared.slot.lock_ok().is_none()
    };
    assert!(taken(&out), "the worker took the bad frame");
    std::thread::sleep(std::time::Duration::from_millis(100));
    // The worker survived: the next frame is accepted and taken too.
    let good = VideoFrame::rgba(64, 64, vec![9u8; 64 * 64 * 4].into(), AlphaMode::Opaque);
    out.send(good).unwrap();
    assert!(taken(&out), "the worker still takes frames");
    assert!(out.worker.as_ref().is_some_and(|w| !w.is_finished()));
}

#[test]
fn bgra_frames_are_rgba_frames_but_for_the_byte_order() {
    let f = VideoFrame::bgra(4, 2, vec![1u8; 4 * 2 * 4].into(), AlphaMode::Opaque);
    let Pixels::Rgba { stride, bgr, .. } = f.pixels else {
        panic!("BGRA is packed 8-bit");
    };
    assert!(bgr && stride == 16);
    let f = VideoFrame::rgba(4, 2, vec![1u8; 32].into(), AlphaMode::Opaque);
    assert!(matches!(f.pixels, Pixels::Rgba { bgr: false, .. }));
    // Padded rows (a screen's), checked as RGBA's are.
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Bgra")).unwrap();
    let bgra = |data: Vec<u8>| {
        let pixels = Pixels::Rgba {
            data: data.into(),
            stride: 24,
            alpha: AlphaMode::Opaque,
            bgr: true,
        };
        VideoFrame::new(4, 2, pixels)
    };
    out.send(bgra(vec![7u8; 24 + 16])).unwrap();
    assert!(out.send(bgra(vec![7u8; 32])).is_err());
}

/// A P016 frame (16-bit 4:2:0): half the chroma rows (rounded up), checked for its own
/// length, and taken apart into Y and 4:2:0 Cb, Cr planes.
#[test]
fn p016_frames_have_half_the_chroma_rows() {
    let (w, h) = (4usize, 3usize);
    // Y 0..12, then two chroma rows of (Cb, Cr) pairs: 100+k for Cb, 200+k for Cr.
    let mut d: Vec<u16> = (0..(w * h) as u16).collect();
    for k in 0..(w / 2 * 2) as u16 {
        d.extend([100 + k, 200 + k]);
    }
    let planes = super::frames::planes16(&d, w, h, h.div_ceil(2));
    assert_eq!(
        planes
            .iter()
            .map(|p| (p.width, p.height))
            .collect::<Vec<_>>(),
        [(4, 3), (2, 2), (2, 2)]
    );
    assert_eq!(planes[1].data, [100, 101, 102, 103]);
    assert_eq!(planes[2].data, [200, 201, 202, 203]);
    let f = VideoFrame::p016(w, h, d.clone().into());
    assert!(matches!(f.pixels, Pixels::P016(_)));
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("P016")).unwrap();
    out.send(f).unwrap();
    assert!(out.send(VideoFrame::p016(w, h, d[..19].into())).is_err());
    // A P216 frame of the same size needs every chroma row: 24 samples.
    assert!(out.send(VideoFrame::p216(w, h, d.clone().into())).is_err());
}

#[test]
fn output_names_must_fit_one_label() {
    let full = |n: &str| format!("CHURCH-SERVER ({n})");
    assert!(check_name("Program", &full("Program")).is_ok());
    // 63 bytes exactly is fine, 64 is not; multi-byte characters count as bytes.
    let fits = "x".repeat(MAX_FULL_NAME - full("").len());
    assert!(check_name(&fits, &full(&fits)).is_ok());
    let over = format!("{fits}x");
    let e = check_name(&over, &full(&over)).unwrap_err();
    assert!(
        e.to_string().contains(&format!("may have {}", fits.len())),
        "{e}"
    );
    let accents = "é".repeat(fits.len() / 2 + 1);
    assert!(check_name(&accents, &full(&accents)).is_err());
    assert!(check_name(" ", &full(" ")).is_err());
    assert!(check_name("A\nB", &full("A\nB")).is_err());
}

#[test]
fn timecodes_follow_the_real_rate_not_the_label() {
    // On a clock started at 0, and on one started at site time (100 ns since 1970): the
    // same timecodes, shifted.
    for start in [0, 17_650_000_000_000_000i64] {
        // 30.000 fps sent under a 29.97 label, with ±2 ms of hand-over jitter.
        let label = 333_667;
        let mut expected = None;
        let (mut worst, mut worst_step) = (0i64, 0i64);
        let mut prev: Option<i64> = None;
        for n in 0..3000i64 {
            let jitter = [0, 20_000, -20_000, 7_000][(n % 4) as usize];
            let real = start + (n * 333_333 + jitter).max(0);
            let tc = clock_tc(real, expected, label / 2, label / 8);
            expected = Some(tc + label);
            worst = worst.max((tc - start - n * 333_333).abs());
            if let Some(p) = prev {
                worst_step = worst_step.max((tc - p - 333_333).abs());
            }
            prev = Some(tc);
        }
        assert!(worst < 50_000, "within 5 ms of the clock: {worst}");
        assert!(worst_step < 10_000, "no jumps: {worst_step}");
    }
}

/// A clock's time at a moment `age` before it was read: its start plus the time since,
/// never before its start, also at site time (no overflow near 1.7 × 10¹⁷).
#[test]
fn an_output_clock_reads_its_start_plus_the_time_since() {
    use super::clock::tc_at;
    use std::time::Duration as D;
    let start = 17_650_000_000_000_000i64;
    assert_eq!(tc_at(start, D::ZERO, D::ZERO), start);
    assert_eq!(tc_at(start, D::from_secs(2), D::ZERO), start + 20_000_000);
    assert_eq!(
        tc_at(start, D::from_secs(2), D::from_millis(40)),
        start + 19_600_000
    );
    // A moment before the start reads the start.
    assert_eq!(tc_at(start, D::from_millis(10), D::from_secs(1)), start);
    // A year on, still exact.
    let year = D::from_secs(365 * 86_400);
    assert_eq!(tc_at(start, year, D::ZERO), start + 315_360_000_000_000);
    assert_eq!(tc_at(i64::MAX - 5, year, D::ZERO), i64::MAX, "saturates");
}

/// Outputs started while the site clock is usable read site time, so two of them started
/// apart read the same at one moment; when the site clock goes or comes, a running
/// clock keeps counting instead of jumping to the other clock.
#[test]
fn output_clocks_read_site_time_and_never_jump_when_it_comes_or_goes() {
    // A site an hour ahead of this machine's system clock (as the grandmaster of a
    // network that keeps its own time may be).
    let hour = 36_000_000_000i64;
    let site = |gm: &str| {
        let sys = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_nanos() as crate::ptp::Ns;
        crate::node::clock::set_here(crate::node::clock::ClockInfo {
            state: "master".into(),
            locked: true,
            grandmaster: gm.into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: Some(crate::ptp::Mapping {
                mono_ns: crate::ptp::mono_ns(),
                site_ns: sys
                    + (crate::ptp::UTC_OFFSET_S as crate::ptp::Ns * 1_000_000_000)
                    + hour as crate::ptp::Ns * 100,
                rate: 1.0,
            }),
        });
    };
    let close = |a: i64, b: i64, within: i64| (a - b).abs() < within;
    site("00-1d-00-00-00-00-5e-21");
    let first = OutputClock::new();
    std::thread::sleep(Duration::from_millis(30));
    let second = OutputClock::new();
    let now = Instant::now();
    let (a, b) = (first.at(now), second.at(now));
    assert!(close(a, b, 10_000), "one time at one moment: {a} {b}");
    let stamp = now_100ns();
    assert!(close(a, stamp, 100_000), "site time: {a} {stamp}");
    // A moment 20 ms ago (after its start, 30 ms ago): 20 ms earlier.
    let back = first.at(now - Duration::from_millis(20));
    assert!(close(a - back, 200_000, 10_000), "{a} {back}");
    // The site clock lost: the clocks keep counting (no hour back).
    let before = first.now();
    crate::node::clock::forget_here();
    let after = first.now();
    assert!(
        after >= before && after - before < 100_000,
        "{before} {after}"
    );
    // One started without it reads the system's clock; the site clock coming back
    // (an hour ahead) doesn't move it.
    let own = OutputClock::new();
    let sys = now_100ns();
    assert!(close(own.now(), sys, 100_000), "the system's clock");
    let before = own.now();
    site("00-1d-00-00-00-00-5e-21");
    let after = own.now();
    assert!(
        after >= before && after - before < 100_000,
        "{before} {after}"
    );
    crate::node::clock::forget_here();
}

#[test]
fn audio_timecodes_count_samples_exactly() {
    // An hour of 512-sample blocks at 48 kHz: rounding each block lost 22.5 ms.
    let mut c = super::AudioClock {
        base: 1_000,
        samples: 0,
        rate: 48_000,
    };
    for _ in 0..337_500 {
        c.samples += 512;
    }
    assert_eq!(c.next(), 1_000 + 3600 * 10_000_000);
}

#[test]
fn sound_at_a_rate_receivers_dont_play_is_refused() {
    let at = |rate: u32| check_audio(&AudioBlock::new(rate, vec![vec![0.0; 480]; 2]));
    for rate in [0, 7_999, 384_001] {
        assert!(at(rate).is_err(), "{rate} Hz");
    }
    for rate in [8_000, 44_100, 384_000] {
        assert!(at(rate).is_ok(), "{rate} Hz");
    }
}

#[test]
fn audio_blocks_receivers_would_reject_are_refused() {
    let block = |c: usize, n: usize| AudioBlock::new(48_000, vec![vec![0.0; n]; c]);
    let total = crate::media::MAX_AUDIO_TOTAL;
    assert!(
        check_audio(&block(256, total / 256 + 1)).is_err(),
        "256 channels"
    );
    assert!(check_audio(&block(128, total / 128 + 1)).is_err());
    assert!(check_audio(&block(128, total / 128)).is_ok());
    assert!(check_audio(&block(2, 48_000)).is_ok());
}

/// A block sent is not copied on its way (shared sound buffers): what
/// two outputs' taps get of one block is the sender's own buffer, and a pool's buffer
/// comes back once the outputs have let go of it.
#[test]
fn a_sound_block_is_shared_not_copied() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let a = Output::new(&publisher, OutputConfig::new("Shared A")).unwrap();
    let b = Output::new(&publisher, OutputConfig::new("Shared B")).unwrap();
    let got = Arc::new(Mutex::new(Vec::<Samples>::new()));
    let tap = |o: &Output| {
        let got = got.clone();
        o.tap(move |f| got.lock_ok().extend(f.audio.iter().cloned()))
    };
    let (ta, tb) = (tap(&a), tap(&b));
    let pool = SamplePool::new(4);
    let mut v = pool.take(480);
    v.fill(0.5);
    let at = v.as_ptr();
    let block = AudioBlock::shared(48_000, vec![pool.share(v)]);
    let mine = block.channels[0].clone();
    a.send_audio(block.clone(), AudioOptions::default())
        .unwrap();
    b.send_audio(block, AudioOptions::default()).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while got.lock_ok().len() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    {
        let got = got.lock_ok();
        assert_eq!(got.len(), 2, "both taps got the block");
        for s in got.iter() {
            assert!(Samples::same(s, &mine), "the sender's buffer, not a copy");
            assert_eq!(s.as_ptr(), at);
        }
    }
    // Let go of everywhere: the buffer is the pool's again.
    got.lock_ok().clear();
    drop((ta, tb, mine, a, b));
    let end = Instant::now() + Duration::from_secs(5);
    while pool.spare() == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(pool.spare(), 1);
    let again = pool.take(480);
    assert_eq!(again.as_ptr(), at);
}

/// Monitoring says the layout pictures went out in: SHQ0 for a P016 frame, a
/// `send_planes` frame's own (it said SHQ2 or SHQ7 from the output's alpha, whatever went).
#[test]
fn the_codec_monitored_is_the_layout_sent() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Codec")).unwrap();
    assert_eq!(
        codec_property(&out.shared),
        "shq2",
        "before the first picture"
    );
    let (w, h) = (16usize, 8usize);
    out.send(VideoFrame::p016(w, h, vec![128 << 8; w * h * 3 / 2].into()))
        .unwrap();
    let end = Instant::now() + std::time::Duration::from_secs(5);
    while codec_property(&out.shared) != "shq0" {
        assert!(Instant::now() < end, "a P016 picture shown as SHQ0");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let plane = |pw: usize, ph: usize| Plane {
        width: pw,
        height: ph,
        data: vec![128; pw * ph],
    };
    out.send_planes(PlanarFrame {
        layout: Fourcc::Shq4,
        width: w,
        height: h,
        planes: Arc::new(vec![plane(w, h), plane(w, h), plane(w, h)]),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    })
    .unwrap();
    assert_eq!(codec_property(&out.shared), "shq4");
}

/// Ready planes above 8 bits go out with their 8-bit rounding beside them, and are refused
/// where their sizes, count or layout aren't the picture's.
#[test]
fn planes_above_8_bits_go_out_beside_their_rounding() {
    use crate::shq::Plane16;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Precise")).unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let _tap = out.tap(move |f: &TappedFrame| {
        g.lock_ok().push((
            f.planes[0].data[0],
            f.precise.as_ref().map(|p| p[0].data[0]),
        ));
    });
    let (w, h) = (16usize, 8usize);
    let precise = |layout: Fourcc| -> Vec<Plane16> {
        layout
            .plane_sizes(w, h)
            .into_iter()
            .map(|(width, height)| Plane16 {
                width,
                height,
                data: vec![514 << 6; width * height],
            })
            .collect()
    };
    let frame = |layout: Fourcc| PlanarFrame {
        layout,
        width: w,
        height: h,
        planes: Arc::new(precise(layout).iter().map(Plane16::to_8bit).collect()),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    };
    for layout in [Fourcc::Shq2, Fourcc::Shq0] {
        out.send_planes_precise(frame(layout), Arc::new(precise(layout)))
            .unwrap();
    }
    // An 8-bit picture after them has none.
    out.send_planes(frame(Fourcc::Shq2)).unwrap();
    // (514 of 1023 is 128.5: rounded up.)
    let ten = (129, Some(514 << 6));
    assert_eq!(*got.lock_ok(), [ten, ten, (129, None)]);
    let refused = |f: PlanarFrame, p: Vec<Plane16>| {
        assert!(matches!(
            out.send_planes_precise(f, Arc::new(p)),
            Err(SendError::BadFrame(_))
        ));
    };
    refused(frame(Fourcc::Shq2), precise(Fourcc::Shq0));
    refused(frame(Fourcc::Shq2), precise(Fourcc::Shq2)[..2].to_vec());
    refused(frame(Fourcc::Shq4), precise(Fourcc::Shq4));
}

/// An 8-bit picture reaches a tap as the very planes that were sent; one above 8 bits, sent
/// with its 8-bit planes' sizes only, has them made when a tap uses them and not before, and
/// sent again it is the same picture. Planes of the wrong size are refused as ever.
#[test]
fn eight_bits_are_made_only_when_asked_for() {
    use crate::picture::sizes_only;
    use crate::shq::Plane16;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Asked")).unwrap();
    let got: Arc<Mutex<Vec<TappedFrame>>> = Arc::default();
    let g = got.clone();
    let _tap = out.tap(move |f: &TappedFrame| g.lock_ok().push(f.clone()));
    let (w, h) = (16usize, 8usize);
    let sizes = Fourcc::Shq2.plane_sizes(w, h);
    let frame = |planes: Vec<Plane>| PlanarFrame {
        width: w,
        height: h,
        planes: Arc::new(planes),
        ..Default::default()
    };
    let eight: Vec<Plane> = sizes
        .iter()
        .map(|&(width, height)| Plane {
            width,
            height,
            data: vec![7; width * height],
        })
        .collect();
    let f = frame(eight);
    let sent = f.planes.clone();
    out.send_planes(f).unwrap();
    let first = got.lock_ok().pop().expect("tapped");
    assert!(first.planes.is_made());
    assert!(Arc::ptr_eq(first.planes.made(), &sent), "no copy of it");
    assert_eq!(first.desc().depth, crate::picture::Depth::Eight);

    let precise: Arc<Vec<Plane16>> = Arc::new(
        sizes
            .iter()
            .map(|&(width, height)| Plane16 {
                width,
                height,
                data: vec![514 << 6; width * height],
            })
            .collect(),
    );
    let f = frame(sizes_only(&sizes));
    for _ in 0..2 {
        out.send_planes_precise(f.clone(), precise.clone()).unwrap();
    }
    assert_eq!(out.stats().repeated, 1, "the same picture again");
    let deep = got.lock_ok().pop().expect("tapped");
    assert!(!deep.planes.is_made(), "nobody asked for 8 bits");
    assert_eq!(deep.planes.sizes(), sizes);
    assert_eq!(deep.desc().depth, crate::picture::Depth::Sixteen);
    assert_eq!(deep.planes[1].data[..], [129; 64], "rounded up");
    assert!(deep.planes.is_made());

    let wrong = frame(sizes_only(&Fourcc::Shq0.plane_sizes(w, h)));
    assert!(matches!(
        out.send_planes_precise(wrong, precise),
        Err(SendError::BadFrame(_))
    ));
    assert!(
        matches!(out.send_planes(f), Err(SendError::BadFrame(_))),
        "no samples at all"
    );
}

/// A picture's own colours go out with it in place of the output's; the next one that says
/// none is in the output's again.
#[test]
fn a_picture_says_its_own_colours() {
    use crate::color::{ColorConfig, Matrix, Primaries, Transfer};
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Own colours")).unwrap();
    let got: Arc<Mutex<Vec<ColorConfig>>> = Arc::default();
    let g = got.clone();
    let _tap = out.tap(move |f: &TappedFrame| g.lock_ok().push(f.color));
    let (w, h) = (16usize, 8usize);
    let plane = |(width, height): (usize, usize)| Plane {
        width,
        height,
        data: vec![128; width * height],
    };
    let hlg = ColorConfig {
        matrix: Matrix::Bt2020,
        transfer: Transfer::Hlg,
        primaries: Primaries::Bt2020,
        ..Default::default()
    };
    for color in [None, Some(hlg), None] {
        out.send_planes(PlanarFrame {
            width: w,
            height: h,
            planes: Arc::new(
                Fourcc::Shq2
                    .plane_sizes(w, h)
                    .into_iter()
                    .map(plane)
                    .collect(),
            ),
            color,
            ..Default::default()
        })
        .unwrap();
    }
    let said: Vec<_> = got
        .lock_ok()
        .iter()
        .map(|c| (c.matrix, c.transfer, c.primaries))
        .collect();
    let usual = (Matrix::Bt709, Transfer::Sdr, Primaries::Bt709);
    assert_eq!(
        said,
        [
            usual,
            (Matrix::Bt2020, Transfer::Hlg, Primaries::Bt2020),
            usual
        ]
    );
}

#[test]
fn frames_carry_the_site_clocks_tag_while_it_is_usable() {
    crate::node::clock::set_test("00-1d-00-00-00-00-5e-11");
    let tag = clock_tag().expect("site clock usable");
    assert_eq!(tag, crate::ext::clock_metadata("00-1d-00-00-00-00-5e-11"));
    assert_eq!(
        crate::ext::parse_clock_metadata(Some(&tag)).as_deref(),
        Some("00-1d-00-00-00-00-5e-11")
    );
    assert_eq!(
        clock_tag(),
        Some(tag),
        "the same text while the grandmaster stays"
    );
    // Another grandmaster: its own tag.
    crate::node::clock::set_test("00-1d-00-00-00-00-5e-12");
    assert_eq!(
        clock_tag(),
        Some(crate::ext::clock_metadata("00-1d-00-00-00-00-5e-12"))
    );
    // Not usable: no tag (timestamps are the system's clock then).
    crate::node::clock::forget_here();
    assert_eq!(clock_tag(), None);
}

/// Sound on a clock of its source's own says nothing of the site's, whatever else is said
/// of it: a receiver takes the timestamps of a marked block as its own site time.
#[test]
fn sound_on_a_clock_of_its_own_is_not_marked() {
    crate::node::clock::set_test("00-1d-00-00-00-00-5e-13");
    let tag = crate::ext::clock_metadata("00-1d-00-00-00-00-5e-13");
    let mark = super::output_audio::sound_mark;
    assert_eq!(mark(false, false).as_ref(), Some(&tag));
    assert_eq!(mark(false, true), Some(crate::ext::with_paced(tag)));
    assert_eq!(mark(true, false), None);
    assert_eq!(mark(true, true), None);
    crate::node::clock::forget_here();
    assert_eq!(mark(false, true), None);
}

/// A picture on a clock of its source's own goes out without the site clock's mark, and the
/// sound with it too, by every way pictures are sent; any other carries it. Its sound goes
/// before it, on its own.
#[test]
fn pictures_on_a_clock_of_their_own_are_not_marked() {
    crate::node::clock::set_test("00-1d-00-00-00-00-5e-14");
    let tag = crate::ext::clock_metadata("00-1d-00-00-00-00-5e-14");
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Own clock")).unwrap();
    // Each frame sent: whether it is a picture, whether it has sound, its mark.
    type Sent = (bool, bool, Option<String>);
    let got: Arc<Mutex<Vec<Sent>>> = Arc::default();
    let g = got.clone();
    out.sender.tap(Arc::new(move |m: &Arc<MediaFrame>| {
        g.lock_ok()
            .push((m.width > 0, !m.audio.is_empty(), m.metadata.clone()));
    }));
    let sound = || Some(AudioBlock::new(48_000, vec![vec![0.5; 480]]));
    let planes = |samples: bool| {
        let sizes = Fourcc::Shq2.plane_sizes(16, 8);
        Arc::new(
            sizes
                .into_iter()
                .map(|(width, height)| Plane {
                    width,
                    height,
                    data: vec![128; if samples { width * height } else { 0 }],
                })
                .collect::<Vec<_>>(),
        )
    };
    for own_clock in [false, true] {
        let mark = (!own_clock).then(|| tag.clone());
        let both = vec![(false, true, mark.clone()), (true, false, mark.clone())];
        let frame = |samples: bool| PlanarFrame {
            width: 16,
            height: 8,
            planes: planes(samples),
            own_clock,
            audio: sound(),
            ..Default::default()
        };
        out.send_planes(frame(true)).unwrap();
        assert_eq!(std::mem::take(&mut *got.lock_ok()), both, "planes");
        let deep = Fourcc::Shq2.plane_sizes(16, 8).into_iter();
        let deep = deep.map(|(width, height)| crate::shq::Plane16 {
            width,
            height,
            data: vec![514 << 6; width * height],
        });
        out.send_planes_precise(frame(false), Arc::new(deep.collect()))
            .unwrap();
        assert_eq!(std::mem::take(&mut *got.lock_ok()), both, "16 bits");
        // (A picture whose samples are written elsewhere isn't a tap's: its sound is.)
        out.send_planes_filled(frame(false), &mut |_| false)
            .unwrap();
        let filled = std::mem::take(&mut *got.lock_ok());
        assert_eq!(filled[0], both[0], "filled in place");
        // The RGBA ones, made on the output's own thread.
        let mut f = VideoFrame::rgba(16, 8, vec![9; 16 * 8 * 4].into(), AlphaMode::Opaque);
        (f.own_clock, f.audio) = (own_clock, sound());
        out.send(f).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while got.lock_ok().len() < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(std::mem::take(&mut *got.lock_ok()), both, "RGBA");
    }
    crate::node::clock::forget_here();
}

/// Sound attached to pictures that give no timecode leaves before them, with exactly the
/// timecode each picture then goes out with, however unevenly they are handed over. The
/// sound of a picture that was replaced goes out all the same.
#[test]
fn attached_sound_has_its_pictures_timecode() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Attached")).unwrap();
    // The timecodes of the sound sent, and of the pictures.
    type Times = (Vec<i64>, Vec<i64>);
    let got: Arc<Mutex<Times>> = Arc::default();
    let g = got.clone();
    out.sender.tap(Arc::new(move |m: &Arc<MediaFrame>| {
        let mut g = g.lock_ok();
        if m.width > 0 {
            g.1.push(m.timecode);
        } else {
            g.0.push(m.timecode);
        }
    }));
    let send = |n: u8| {
        let mut f = VideoFrame::rgba(16, 8, vec![n; 16 * 8 * 4].into(), AlphaMode::Opaque);
        f.audio = Some(AudioBlock::new(48_000, vec![vec![0.5; 1600]]));
        out.send(f).unwrap();
    };
    // Waits for the picture of the newest sound: the last one is never replaced.
    let newest_is_out = || {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            {
                let g = got.lock_ok();
                if g.1.last().is_some() && g.1.last() == g.0.last() {
                    return true;
                }
            }
            if Instant::now() > end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    for n in 0..12u8 {
        send(n);
        assert!(newest_is_out(), "picture {n}: {:?}", got.lock_ok());
        std::thread::sleep(Duration::from_millis([33, 27, 41, 60][n as usize % 4]));
    }
    {
        let g = got.lock_ok();
        assert_eq!((g.0.len(), &g.0), (12, &g.1), "each at its picture's time");
    }
    // Faster than they can all be made: some pictures are replaced, no sound is.
    (0..100).for_each(send);
    assert!(newest_is_out(), "{:?}", got.lock_ok());
    let g = got.lock_ok();
    assert_eq!(g.0.len(), 112, "every sound");
    assert!(g.1.iter().all(|t| g.0.contains(t)), "{g:?}");
}

#[test]
fn capture_moments_are_stamped_on_the_clock_frames_are_stamped_with() {
    // Site time: the mapping at the moment, less TAI − UTC, in 100 ns.
    let map = crate::ptp::Mapping {
        mono_ns: 5_000_000_000,
        site_ns: 1_700_000_000_000_000_000,
        rate: 1.0,
    };
    let utc = (1_700_000_000_000_000_000i128 - 37_000_000_000) / 100;
    let now = 5_000_000_000;
    let at = |mono| super::clock::stamp_at(mono, now, Some(map), || panic!("not asked"));
    assert_eq!(at(now) as i128, utc, "now: as frames sent now are stamped");
    assert_eq!(at(now - 40_000_000) as i128, utc - 400_000, "40 ms ago");
    // The system's clock without a usable site clock, less the age.
    let sys = 17_000_000_000_000_000;
    assert_eq!(super::clock::stamp_at(now, now, None, || sys), sys);
    assert_eq!(
        super::clock::stamp_at(now - 40_000_000, now, None, || sys),
        sys - 400_000
    );
    // A moment still to come is now: never a stamp in the future.
    assert_eq!(at(now + 1_000_000_000) as i128, utc);
    assert_eq!(super::clock::stamp_at(now + 9, now, None, || sys), sys);
}

/// The distance between site time and the system's clock runs out at 500 ppm once the
/// site clock is gone, towards zero from either side, and never past it.
#[test]
fn a_lost_site_clocks_distance_runs_out_slowly() {
    use super::clock::slewed;
    // 200 ms apart (100 ns units): all of it at first, half after 200 s, none after 400 s.
    assert_eq!(slewed(2_000_000, 0), 2_000_000);
    assert_eq!(slewed(2_000_000, 200_000_000_000), 1_000_000);
    assert_eq!(slewed(2_000_000, 400_000_000_000), 0);
    assert_eq!(slewed(2_000_000, 900_000_000_000), 0);
    assert_eq!(slewed(-2_000_000, 200_000_000_000), -1_000_000);
    assert_eq!(slewed(-2_000_000, 900_000_000_000), 0);
    assert_eq!(slewed(0, 5), 0);
    assert_eq!(slewed(2_000_000, -5), 2_000_000);
}

/// The luma of a line of [`woven_planes`]: the first field (even lines) dark, the second
/// bright.
fn field_luma(line: usize) -> u8 {
    if line.is_multiple_of(2) { 60 } else { 180 }
}

/// A `w` × `h` 4:2:2 picture of two woven fields.
fn woven_planes(w: usize, h: usize) -> Arc<Vec<Plane>> {
    let chroma = Plane {
        width: w / 2,
        height: h,
        data: vec![128; w / 2 * h],
    };
    Arc::new(vec![
        Plane {
            width: w,
            height: h,
            data: (0..w * h).map(|i| field_luma(i / w)).collect(),
        },
        chroma.clone(),
        chroma,
    ])
}

fn send_woven(out: &Output, w: usize, h: usize, planes: &Arc<Vec<Plane>>) {
    out.send_planes(PlanarFrame {
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        planes: planes.clone(),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    })
    .unwrap();
}

/// An interlaced output's pictures reach a receiver as two fields, each its own lines
/// (`raw_fields`), that weave into the frame sent; progressive again once it says so.
#[test]
fn an_interlaced_output_sends_its_fields() {
    use crate::input::{Input, InputConfig, InputEvent, weave_fields};
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Fields")).unwrap();
    out.set_interlaced(true);
    let input = Input::open(InputConfig {
        raw_fields: true,
        ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
    })
    .unwrap();
    let (w, h) = (64usize, 32usize);
    let planes = woven_planes(w, h);
    let (mut first, mut woven, mut whole) = (None, 0, false);
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && !whole {
        send_woven(&out, w, h, &planes);
        while let Some(e) = input.recv(Duration::from_millis(30)) {
            let InputEvent::Video(v) = e else { continue };
            match v.header.field_id {
                1 => first = Some(v.picture),
                2 => {
                    let Some(f1) = first.take() else { continue };
                    assert_eq!((f1.height, v.picture.height), (h / 2, h / 2));
                    let p = weave_fields(&f1, &v.picture).expect("the fields match");
                    assert_eq!((p.width, p.height), (w, h));
                    for (line, row) in p.planes[0].data.chunks(w).enumerate() {
                        assert!(
                            row[0].abs_diff(field_luma(line)) <= 4,
                            "line {line}: {}",
                            row[0]
                        );
                    }
                    woven += 1;
                    if woven == 3 {
                        out.set_interlaced(false);
                    }
                }
                _ => {
                    assert!(woven >= 3, "a whole picture from an interlaced output");
                    assert_eq!(v.picture.height, h);
                    whole = true;
                }
            }
        }
    }
    assert!(whole, "{woven} frames of two fields, then no whole picture");
}

/// An interlaced output's pictures reach a receiver whole by default, marked interlaced and
/// with their colours, over the network and taken in-process alike.
#[test]
fn an_interlaced_output_is_received_as_whole_frames() {
    use crate::input::{Input, InputConfig, InputEvent};
    for local in [false, true] {
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let out = Output::new(&publisher, OutputConfig::new("Whole frames")).unwrap();
        out.set_interlaced(true);
        out.set_color(&crate::color::ColorConfig {
            matrix: crate::color::Matrix::Bt601,
            ..Default::default()
        });
        let input = Input::open(InputConfig {
            local,
            ..InputConfig::new(&format!("127.0.0.1:{}", out.port()))
        })
        .unwrap();
        let (w, h) = (64usize, 32usize);
        let planes = woven_planes(w, h);
        let mut frames = 0;
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && frames < 3 {
            send_woven(&out, w, h, &planes);
            while let Some(e) = input.recv(Duration::from_millis(30)) {
                let InputEvent::Video(v) = e else { continue };
                assert_eq!((v.picture.width, v.picture.height), (w, h));
                assert_eq!(v.header.height as usize, h);
                assert!(v.header.interlaced(), "local {local}");
                assert_eq!(v.color.matrix, "bt_601", "local {local}");
                for (line, row) in v.picture.planes[0].data.chunks(w).enumerate() {
                    let want = field_luma(line);
                    assert!(row[0].abs_diff(want) <= 4, "line {line}: {}", row[0]);
                }
                frames += 1;
            }
        }
        assert!(frames >= 3, "local {local}: {frames} frames");
    }
}

/// Ready planes sent again keep their content id; anything else about the picture changed
/// is a new one, and planes with their sizes only never stand for one another.
#[test]
fn only_the_same_ready_planes_keep_their_id() {
    use crate::shq::Plane16;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Ids")).unwrap();
    let planes = |v: u8| {
        let plane = |(width, height): (usize, usize)| Plane {
            width,
            height,
            data: vec![v; width * height],
        };
        let sizes = Fourcc::Shq2.plane_sizes(16, 8);
        Arc::new(sizes.into_iter().map(plane).collect::<Vec<_>>())
    };
    let frame = |planes: &Arc<Vec<Plane>>| PlanarFrame {
        layout: Fourcc::Shq2,
        width: 16,
        height: 8,
        planes: planes.clone(),
        timestamp: None,
        timecode: None,
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
    };
    let (a, b) = (planes(1), planes(1));
    let id = |p: &Arc<Vec<Plane>>| out.planes_id(&frame(p), true, None);
    let first = id(&a);
    assert_eq!(id(&a), first, "the same planes");
    assert_eq!(out.stats().repeated, 1);
    let other = id(&b);
    assert_ne!(other, first, "other planes, though alike");
    assert_ne!(id(&a), first, "not the last ones sent");
    // The 16-bit planes beside them.
    let deep: [Arc<Vec<Plane16>>; 2] = [Arc::default(), Arc::default()];
    let with = |d: &Arc<Vec<Plane16>>| out.planes_id(&frame(&a), true, Some(d));
    let plain = id(&a);
    let precise = with(&deep[0]);
    assert_ne!(precise, plain);
    assert_eq!(with(&deep[0]), precise);
    assert_ne!(with(&deep[1]), precise);
    assert_ne!(id(&a), precise);
    // Sizes only: always new, and nothing before them is taken up again after.
    let last = id(&a);
    let sizes = [0, 1].map(|_| out.planes_id(&frame(&a), false, None));
    assert_ne!(sizes[0], sizes[1]);
    assert_ne!(id(&a), last);
    // Planes let go of are nothing's.
    let gone = id(&b);
    drop(b);
    assert_ne!(id(&planes(1)), gone);
}

/// Pictures sent while nothing takes them aren't converted, but for the first; their sound
/// goes on.
#[test]
fn pictures_nothing_takes_rest_and_their_sound_goes_on() {
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Rests")).unwrap();
    let got = Arc::new(Mutex::new((0u32, 0u32)));
    let g = got.clone();
    let _tap = out.tap_while(
        || false,
        move |f| {
            let mut g = g.lock_ok();
            g.0 += u32::from(f.width > 0);
            g.1 += u32::from(!f.audio.is_empty());
        },
    );
    let end = Instant::now() + Duration::from_secs(10);
    for v in 1..=5u8 {
        let mut f = VideoFrame::rgba(16, 8, vec![v; 16 * 8 * 4].into(), AlphaMode::Opaque);
        f.audio = Some(AudioBlock::new(48_000, vec![vec![0.5; 480]]));
        out.send(f).unwrap();
        // (Each taken before the next: a waiting one would be replaced.)
        while out.stats().rested < u64::from(v) - 1 || out.shared.slot.lock_ok().is_some() {
            assert!(Instant::now() < end, "{:?}", out.stats());
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    while got.lock_ok().1 < 5 {
        assert!(Instant::now() < end, "sound lost: {:?}", got.lock_ok());
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(out.stats().rested, 4);
    assert!(got.lock_ok().0 <= 1, "{:?}", got.lock_ok());
}
