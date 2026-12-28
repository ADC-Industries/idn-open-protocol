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
            let (due, wake, _) = next_frame(Some((start, p, 0)), p, lead, now);
            assert!(
                wake >= now && wake <= now + p,
                "made within a period, at {ms} ms"
            );
            assert_eq!((due - start).as_nanos() % p.as_nanos(), 0, "on a frame");
            assert_eq!(due - wake, lead);
        }
    }
    // The clock's own frame is the next while its making is still ahead, and the frames
    // are numbered on from it (the frame clock gives the frame it waits for).
    let lead = p / 2;
    assert_eq!(
        next_frame(Some((start + p, p, 7)), p, lead, start),
        (start + p, start + p - lead, 7)
    );
    assert_eq!(
        next_frame(Some((start + p, p, 7)), p, lead, start + p * 3 / 4),
        (start + p * 2, start + p * 2 - lead, 8)
    );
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
    let [_, cb, cr] = f.planes_mut();
    for r in 0..h {
        for x in 0..cw {
            cb[r * cw + x] = (16 + (x * 7 + r * 3) % 200) as u8;
            cr[r * cw + x] = (240 - (x + r * 5) % 200) as u8;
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
    let (cb_at, cb) = (f.cb().as_ptr(), f.cb().to_vec());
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
            &small.cr()[(r / 2) * cw..][..cw],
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
    assert_eq!(planes[1].data, small.cb());
    assert_eq!(planes[2].data, small.cr());
    // A 4:2:2 program to a 4:2:2 output: as it is.
    let (planes, sent) = program_planes(
        Composed::Owned(full.clone()),
        Sampling::S422,
        &mut pool,
        &mut shared,
    );
    assert_eq!(sent, Sampling::S422);
    assert_eq!(planes[1].data, full.cb());
}

/// A picture passed through to the program (shared, not composed) in the chroma its output
/// takes goes with its own planes: the same memory, no copy, nothing kept for it,
/// and the planes the old copy gave (`clone`, `into_planes`).
#[test]
fn a_passed_through_program_picture_is_sent_without_a_copy() {
    use crate::frame::Sampling;
    let (w, h) = (64, 35);
    let pictures = [
        (chroma_test_frame(w, h), Sampling::S422),
        (chroma_test_frame(w, h).into_420(), Sampling::S420),
    ];
    for (pic, want) in pictures {
        let pic = Arc::new(pic);
        let own = pic.planes_shared(None).expect("its samples are here");
        let (mut pool, mut shared) = (Vec::new(), None);
        let (planes, sent) =
            program_planes(Composed::Shared(pic.clone()), want, &mut pool, &mut shared);
        assert_eq!(sent, want);
        assert!(
            Arc::ptr_eq(&planes, &own),
            "{want:?}: the picture's own planes"
        );
        assert_eq!(planes[0].data.as_ptr(), pic.y().as_ptr());
        assert!(
            pool.is_empty() && shared.is_none(),
            "{want:?}: nothing kept for it"
        );
        assert_eq!(*planes, (*pic).clone().into_planes());
        assert_eq!(
            (planes[1].width, planes[1].height),
            (32, want.chroma_height(h))
        );
    }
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
    sizes.clear_planes(w, h, Sampling::S420);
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

/// The program goes out 4:2:0 (§S.2a) only composed so and with no receiver on it that
/// needs 4:2:2: receivers that say they take 4:2:0 (IDN's, §E.16.4) don't count; an NDI
/// one does, and so would an encrypted multicast member without a session; an HDR program
/// follows the same rule; streams, recordings and GPU encoders alone take it as it is
/// (they aren't asked about at all).
#[test]
fn the_program_goes_out_420_unless_a_receiver_needs_422() {
    use crate::frame::Sampling;
    let none = || 0;
    assert!(takes_420(Sampling::S420, 0, none));
    assert!(!takes_420(Sampling::S422, 0, none));
    assert!(!takes_420(Sampling::S420, 1, none), "an NDI receiver");
    assert!(
        !takes_420(Sampling::S420, 0, || 2),
        "encrypted multicast members without sessions"
    );
    // Not asked for the multicast count when it can't change the answer.
    assert!(!takes_420(Sampling::S422, 0, || unreachable!()));
    assert!(!takes_420(Sampling::S420, 1, || unreachable!()));
}

/// The GPU compositor's output for the mode and the feed (§S.2a): 4:2:0 written as it is
/// for an output that takes it (straight into shared memory too: its readers take
/// 4:2:0); else 4:2:2, from 4:2:0 in the same pass.
#[cfg(feature = "gpu")]
#[test]
fn the_gpu_writes_420_only_for_a_420_feed() {
    use crate::frame::Sampling;
    use crate::gpu::OutChroma;
    assert_eq!(out_chroma_of((Sampling::S422, false)), OutChroma::S422);
    assert_eq!(out_chroma_of((Sampling::S422, true)), OutChroma::S422);
    assert_eq!(out_chroma_of((Sampling::S420, true)), OutChroma::S420);
    assert_eq!(out_chroma_of((Sampling::S420, false)), OutChroma::S420As422);
}

/// A mix's multiview tile (§S.11): a mix that follows the program shows the program's
/// scene (its own buses are never set: the tile was black), others their own program bus
#[test]
fn a_following_mix_tile_shows_the_programs_scene() {
    let mix = |follow: bool, program: Option<u32>| MixState {
        name: "Vertical".into(),
        slot: 0,
        width: 1080,
        height: 1920,
        program,
        preview: None,
        kind: Kind::Cut,
        duration: 1.0,
        position: 0.0,
        running: false,
        follow,
        dropped: Default::default(),
    };
    assert_eq!(mix(true, None).tile_bus(Some(7)), Some(7));
    assert_eq!(mix(false, Some(3)).tile_bus(Some(7)), Some(3));
    assert_eq!(mix(false, None).tile_bus(Some(7)), None);
}

/// A sound-track recording whose writer is behind (its queue full) gets a frame's sound
/// with a later frame's, stamped from its own start; past 2 s behind, the oldest is
/// dropped and counted, never lost without a word (each such frame
/// was dropped, a gap in every track).
#[test]
fn a_slow_track_writer_gets_the_sound_later() {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut reg = TracksReg {
        id: 1,
        stems: Vec::new(),
        lines: TrackLines::default(),
        tx,
        owed: Owed::new("a test"),
    };
    let (rate, fps) = (48_000, (30, 1));
    let block = |v: f32| vec![vec![v; 1600], vec![-v; 1600]];
    reg.send(block(0.1), rate, fps, (0, 100));
    // The queue is full: these two are held, not dropped.
    reg.send(block(0.2), rate, fps, (333_333, 333_433));
    reg.send(block(0.3), rate, fps, (666_666, 666_766));
    let first = rx.try_recv().unwrap();
    assert_eq!(first.audio, block(0.1));
    assert_eq!((first.timecode, first.timestamp), (0, 100));
    reg.send(block(0.4), rate, fps, (1_000_000, 1_000_100));
    let next = rx.try_recv().unwrap();
    assert_eq!((next.timecode, next.timestamp), (333_333, 333_433));
    let mut all = block(0.2);
    for v in [0.3, 0.4] {
        for (a, b) in all.iter_mut().zip(block(v)) {
            a.extend(b);
        }
    }
    assert_eq!(next.audio, all);
    assert!(rx.try_recv().is_err());
    assert_eq!(reg.owed.dropped(), 0);

    // A writer 61 frames behind: one frame (1600 samples) over 2 s is dropped, the rest
    // stamped from the sound kept.
    reg.send(block(0.5), rate, fps, (0, 0));
    for k in 0..61 {
        let t = 10_000_000 + k * 333_333;
        reg.send(block(1.0), rate, fps, (t, t + 100));
    }
    assert_eq!(reg.owed.dropped(), 1600);
    assert_eq!(rx.try_recv().unwrap().audio, block(0.5));
    reg.send(vec![Vec::new(), Vec::new()], rate, fps, (0, 0));
    let late = rx.try_recv().unwrap();
    assert_eq!((late.timecode, late.timestamp), (10_333_333, 10_333_433));
    assert_eq!(late.audio[0].len(), 96_000);
    assert_eq!(late.audio[1].len(), 96_000);
}

/// The Preview output's sound is stamped by its input's own lag: 35 ms before the picture when
/// it is that much older, its delays not counted (they are meant), what a desk has it late
/// beyond them taken off, and after a stall from the first frame passed over.
#[test]
fn the_previews_sound_is_stamped_by_its_own_age() {
    const MS: i64 = 10_000;
    let sw = Switcher::start(SwitcherConfig {
        name: "PreviewAge".into(),
        width: 64,
        height: 36,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    // (Not in the switcher's own list any more: only this test uses its lane.)
    let slot = sw.shared.inputs.lock_ok().remove(&id).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let mixer = Mixer::new(48_000, 2, "preview test");
    let picture = 1_000_000 * MS;
    slot.sound.picture_ts.store(picture, Ordering::Relaxed);
    // An empty lane: its next sample is the one after the last that came.
    let sound_at = |at: i64, latency_ms: u32| {
        let lane = mixer.lane(&LaneConfig::default());
        *slot.sound.preview_lane.lock_ok() = Some((lane, latency_ms, Some(at)));
    };
    let frame = Span::of(48_000, (30, 1), 10, 16_000);
    // 9 frames (300 ms) passed over.
    let stalled = Span::of(48_000, (30, 1), 20, 17_600);
    let new = || PreviewOut::new(&sw.shared, SceneDrawer::default());
    let mut p = new();
    sound_at(picture - 35 * MS, SOUND_BUFFER_MS);
    assert_eq!(p.sound_age(&slot, &frame).1, -35 * MS);
    assert_eq!(p.sound_age(&slot, &stalled).1, -335 * MS);
    slot.sound.desk_late_us.store(20_000, Ordering::Relaxed);
    assert_eq!(p.sound_age(&slot, &frame).1, -55 * MS);
    slot.sound.desk_late_us.store(0, Ordering::Relaxed);
    // Held back by 100 ms as asked.
    let mut p = new();
    sound_at(picture - 135 * MS, SOUND_BUFFER_MS + 100);
    assert_eq!(p.sound_age(&slot, &frame).1, -35 * MS);
    // No picture to go by: as its frame.
    let mut p = new();
    slot.sound.picture_ts.store(0, Ordering::Relaxed);
    assert_eq!(p.sound_age(&slot, &frame).1, 0);
    *slot.sound.preview_lane.lock_ok() = None;
    sw.shared.inputs.lock_ok().insert(id, slot);
}

/// An input's own recording whose worker is held up: each frame's sound that waits goes with
/// the next frame it can take, stamped with the time it was taken at and not that frame's, so
/// every block begins where the one before ended; the pictures keep their own. Past 2 s the
/// oldest is dropped and counted, and the stamp is that of what is left.
#[test]
fn a_held_up_own_recording_keeps_its_sounds_time() {
    let sw = Switcher::start(SwitcherConfig {
        name: "OwedIso".into(),
        width: 64,
        height: 36,
        fps: (25, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    // (Not in the switcher's own list any more: only this test's clock takes from it.)
    let slot = sw.shared.inputs.lock_ok().remove(&id).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    *slot.pics.latest.lock_ok() = Some(Arc::new(Frame::solid(64, 36, Ycc::BLACK)));
    let inputs = BTreeMap::from([(id, slot.clone())]);
    let (tx, rx) = std::sync::mpsc::sync_channel::<IsoItem>(1);
    slot.rec
        .iso
        .lock_ok()
        .push((1, tx, Owed::new("a test"), Arc::new(TapState::default())));
    let period = 400_000i64;
    let frame = |k: i64| {
        let block = vec![vec![k as f32; 1920]; 2];
        let now = Instant::now();
        slot.rec
            .sound
            .lock_ok()
            .push(&block, 48_000, Duration::ZERO, now);
        let span = Span::of(48_000, (25, 1), k as u64, k as u64 * 1920);
        iso_frame(&inputs, (k * period, k * period + 7), &span);
    };
    let took = || {
        let (_, sound, _, picture, at) = rx.try_recv().unwrap();
        (sound[0].len(), sound[0][0], picture.0, at)
    };
    // The worker takes the first; six frames wait; then one a frame again.
    for k in 0..7 {
        frame(k);
    }
    assert_eq!(took(), (1920, 0.0, 0, (0, 7)));
    frame(7);
    let (n, first, picture, at) = took();
    assert_eq!((n, first), (7 * 1920, 1.0));
    assert_eq!((picture, at), (7 * period, (period, period + 7)));
    frame(8);
    assert_eq!(
        took(),
        (1920, 8.0, 8 * period, (8 * period, 8 * period + 7))
    );
    // 52 frames wait, and one more with the next: three over 2 s are dropped.
    for k in 9..62 {
        frame(k);
    }
    assert_eq!(took().0, 1920);
    frame(62);
    let (n, first, _, at) = took();
    assert_eq!((n, first), (96_000, 13.0));
    assert_eq!(at, (13 * period, 13 * period + 7));
    assert_eq!(slot.rec.iso.lock_ok()[0].2.dropped(), 3 * 1920);
    slot.rec.iso.lock_ok().clear();
    sw.shared.inputs.lock_ok().insert(id, slot);
}

/// An arriving picture's chroma (§S.2a): the codec its header names first (H.264 is 4:2:0
/// whatever planes a decoder gives), then its planes (half the chroma rows is 4:2:0
/// whatever the layout says), then its layout. (Gated on the
/// feature only for the literal's `gpu` field: no GPU is used.)
#[cfg(feature = "gpu")]
#[test]
fn an_inputs_chroma_is_its_codecs_then_its_planes() {
    use crate::chroma::Native;
    use idn_open_protocol::shq::{Format, Picture};
    let video = |header: [u8; 4], fourcc: Fourcc, chroma_rows: usize| {
        let plane = |width: usize, height: usize| Plane {
            width,
            height,
            data: vec![128; width * height],
        };
        idn_open_protocol::input::VideoIn {
            color: Default::default(),
            header: idn_open_protocol::media::VideoHeader {
                fourcc: header,
                width: 8,
                height: 4,
                frame_rate_n: 30,
                frame_rate_d: 1,
                aspect_ratio: 2.0,
                field_id: 0,
                stream: 1,
                timecode: 0,
                timestamp: 0,
                metadata: None,
            },
            picture: Picture {
                fourcc,
                width: 8,
                height: 4,
                format: Format::New,
                quality: 99,
                short_dc: false,
                high_precision: false,
                planes: vec![plane(8, 4), plane(4, chroma_rows), plane(4, chroma_rows)],
                precise: None,
                coefficients: None,
            },
            rgba: None,
            rgb: Default::default(),
            via: "local",
            received: Instant::now(),
            decode_cpu: Duration::ZERO,
            decoder: "",
            gpu: None,
            present_at: None,
            present_site_us: None,
        }
    };
    // The codec in the header first.
    assert_eq!(native_of(&video(*b"H264", Fourcc::Shq2, 4)), Native::S420);
    assert_eq!(native_of(&video(*b"HEVC", Fourcc::Shq2, 4)), Native::S420);
    assert_eq!(
        native_of(&video(Fourcc::Shq0.bytes(), Fourcc::Shq2, 4)),
        Native::S420
    );
    assert_eq!(
        native_of(&video(Fourcc::Shq2.bytes(), Fourcc::Shq0, 2)),
        Native::S422
    );
    // No codec named: half the chroma rows is 4:2:0, else the layout says.
    assert_eq!(native_of(&video(*b"UYVY", Fourcc::Shq2, 2)), Native::S420);
    assert_eq!(native_of(&video(*b"UYVY", Fourcc::Shq2, 4)), Native::S422);
    assert_eq!(native_of(&video(*b"UYVY", Fourcc::Shq9, 4)), Native::S444);
}

/// A title replaced while the titles' thread draws its old copy keeps the new one: the old
/// drawing is not shown over it (the old graphic stayed on air).
#[test]
fn an_old_titles_drawing_does_not_land_over_the_new_one() {
    use crate::title::{Text, Title};
    let sw = Switcher::start(SwitcherConfig {
        name: "TitleRace".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Name", Source::Title).unwrap();
    let title = |s: &str| {
        let text = Text {
            text: s.into(),
            ..Default::default()
        };
        Title::text(text, (0.0, 0.75, 1.0, 0.25), None)
    };
    let old = title("Old");
    sw.set_title(id, old.clone()).unwrap();
    sw.set_title(id, title("New")).unwrap();
    // The titles' thread, with its copy from before the change.
    let slot = sw.slot(id).unwrap();
    draw_title(&sw.shared, &slot, &old).unwrap();
    let shown = sw.shared.titling.title_texts.lock_ok()[&id].clone();
    assert_eq!(shown, vec!["New".to_owned()]);
}

/// A moving title whose picture can no longer be read is not read again at every tick of
/// the titles' thread (four times a second, for as long as it existed).
#[test]
fn a_moving_title_that_cannot_be_drawn_is_tried_again_later() {
    use crate::title::{Layer, LayerKind, Text, Title};
    use std::sync::atomic::AtomicU32;
    let sw = Switcher::start(SwitcherConfig {
        name: "TitleRetry".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    // The picture reads once, then is gone.
    let reads = Arc::new(AtomicU32::new(0));
    let r = reads.clone();
    sw.set_picture_loader(Arc::new(move |_: &str| {
        if r.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
            Ok(Frame::solid(8, 8, Ycc::WHITE))
        } else {
            Err("gone".to_string())
        }
    }));
    let id = sw.add_input("Clock", Source::Title).unwrap();
    let text = Text {
        text: "{clock:s}".into(),
        ..Default::default()
    };
    let mut title = Title::text(text, (0.0, 0.75, 1.0, 0.25), None);
    title.layers.push(Layer {
        rect: (0.0, 0.0, 0.2, 0.2),
        kind: LayerKind::Picture {
            file: "logo.png".into(),
            opacity: 1.0,
        },
        visible: true,
    });
    sw.set_title(id, title).unwrap();
    // Its picture let go (as another title's edit may, meanwhile).
    sw.shared.titling.title_pictures.lock_ok().clear();
    std::thread::sleep(Duration::from_millis(2600));
    // Read once more as the seconds moved (and failed), not at each tick since.
    let n = reads.load(std::sync::atomic::Ordering::Relaxed);
    assert!(n <= 2, "{n} reads");
}

/// A title picture's file replaced under its name is read again and shown; one not changed
/// isn't read again.
#[test]
fn a_title_picture_replaced_under_its_name_is_read_again() {
    use crate::title::{Layer, LayerKind, Text, Title};
    use std::sync::atomic::{AtomicU32, AtomicU64};
    let sw = Switcher::start(SwitcherConfig {
        name: "TitleFiles".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        title_pictures_check: Duration::from_millis(50),
        ..Default::default()
    })
    .unwrap();
    let (reads, bytes) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU64::new(1)));
    let r = reads.clone();
    sw.set_picture_loader(Arc::new(move |_: &str| {
        // (Another size each time: which one is shown can be told.)
        let n = r.fetch_add(1, Ordering::Relaxed) as usize;
        Ok(Frame::solid(8 + 8 * n, 8, Ycc::WHITE))
    }));
    let b = bytes.clone();
    sw.set_title_picture_stamp(Arc::new(move |_: &str| {
        Some(FileStamp {
            modified: None,
            bytes: b.load(Ordering::Relaxed),
        })
    }));
    let id = sw.add_input("Logo", Source::Title).unwrap();
    let mut title = Title::text(Text::default(), (0.0, 0.75, 1.0, 0.25), None);
    title.layers.push(Layer {
        rect: (0.0, 0.0, 0.2, 0.2),
        kind: LayerKind::Picture {
            file: "logo.png".into(),
            opacity: 1.0,
        },
        visible: true,
    });
    sw.set_title(id, title).unwrap();
    let shown = || {
        sw.shared.titling.title_pictures.lock_ok()["logo.png"]
            .picture
            .width
    };
    assert_eq!(shown(), 8);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(reads.load(Ordering::Relaxed), 1, "not changed");
    bytes.store(2, Ordering::Relaxed);
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        || shown() == 16
    ));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(reads.load(Ordering::Relaxed), 2, "read once more only");
}

/// A restarted frame clock drops the Preview output's lanes an earlier run made, as it
/// does the program's and the monitor's (an input's sound stayed mixed
/// into the Preview output under every later preview).
#[test]
fn a_restarted_clock_drops_earlier_preview_lanes() {
    let sw = Switcher::start(SwitcherConfig {
        name: "LaneTest".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    let slot = sw.slot(id).unwrap();
    let lane = sw.shared.sound.preview_mixer.lane(&LaneConfig::default());
    *slot.sound.preview_lane.lock_ok() = Some((lane, SOUND_BUFFER_MS, None));
    drop_earlier_lanes(&sw.shared);
    assert!(slot.sound.preview_lane.lock_ok().is_none());
}

/// Desks' feeds are routed again after a route failed (in a while, not at once) and when
/// a mix is made after the desk spoke, not only when a desk's list changes (
/// neither was ever routed).
#[test]
fn desks_feeds_are_routed_again_after_a_failure_and_for_a_new_mix() {
    let t0 = Instant::now();
    let program = vec![("HOST (Switcher)".to_owned(), 0)];
    let mut due = FeedsDue::default();
    assert!(due.due(true, &program, t0), "news from a desk");
    assert!(!due.due(false, &program, t0), "nothing new");
    due.failed(t0);
    assert!(
        !due.due(false, &program, t0 + FEED_ROUTE_RETRY / 2),
        "not at once"
    );
    assert!(
        due.due(false, &program, t0 + FEED_ROUTE_RETRY),
        "tried again"
    );
    assert!(
        !due.due(false, &program, t0 + FEED_ROUTE_RETRY * 2),
        "it worked"
    );
    let mut with_mix = program.clone();
    with_mix.push(("HOST (Switcher Vertical)".to_owned(), 2));
    assert!(due.due(false, &with_mix, t0), "a mix made later");
    assert!(!due.due(false, &with_mix, t0), "routed once");
}

/// A source of text that can't be opened is tried again after a growing wait, and said
/// once (it was tried four times a second, a captions source's never said).
#[test]
fn a_text_source_that_cant_be_opened_is_tried_less_and_said_once() {
    let t0 = Instant::now();
    let mut u = Unopened::default();
    assert!(u.due("Captions", t0));
    assert!(u.failed("Captions", t0), "said at the first");
    assert!(!u.due("Captions", t0 + Duration::from_millis(250)));
    assert!(u.due("Another", t0), "each on its own");
    let t1 = t0 + Duration::from_secs(1);
    assert!(u.due("Captions", t1));
    assert!(!u.failed("Captions", t1), "not said again");
    assert!(!u.due("Captions", t1 + Duration::from_secs(1)), "longer");
    assert!(u.due("Captions", t1 + Duration::from_secs(2)));
}

/// A network input nothing shows yet is asked for small, and says so; the program's own
/// pictures don't.
#[test]
fn a_network_input_asked_for_small_says_so() {
    let sw = Switcher::start(SwitcherConfig {
        name: "SmallAsked".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let net = sw
        .add_input("Camera", Source::Network("NOBODY (Camera)".into()))
        .unwrap();
    let still = sw.add_input("Red", Source::Colour(Ycc::WHITE)).unwrap();
    let link = |id: u32| sw.slot(id).unwrap();
    assert!(link(net).link.small());
    assert!(!link(still).link.small());
    // Whole ones asked for: small ones may still come for a moment.
    *link(net).link.whole_since.lock_ok() = Some(Instant::now());
    assert!(link(net).link.small());
    *link(net).link.whole_since.lock_ok() = Instant::now().checked_sub(WHOLE_SETTLES);
    assert!(!link(net).link.small());
}

/// A scene saved with a fading layer's visibility changed stops the fade; saved as read,
/// it goes on (a layer hidden while fading in kept rising, then popped).
#[test]
fn a_scene_edit_that_changes_a_fading_layer_stops_its_fade() {
    let sw = Switcher::start(SwitcherConfig {
        name: "FadeEdit".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let sc = sw.add_input("Scene", Source::Scene).unwrap();
    let item = crate::scene::Item {
        fade: 3.0,
        visible: false,
        ..Default::default()
    };
    sw.scene_items(sc, vec![item]).unwrap();
    let layer = sw.shared.layers.scenes.lock_ok()[&sc][0].id;
    sw.scene_layer_visible(sc, layer, true).unwrap();
    let fading = || {
        sw.shared
            .layers
            .layer_fades
            .lock_ok()
            .contains_key(&(sc, layer))
    };
    assert!(fading(), "fading in");
    let mut read = sw.shared.layers.scenes.lock_ok()[&sc].clone();
    sw.scene_items(sc, read.clone()).unwrap();
    assert!(fading(), "saved as read");
    read[0].visible = false;
    sw.scene_items(sc, read).unwrap();
    assert!(!fading(), "hidden by the edit");
}

/// A new global layer made after one with the highest id still gets an id that can be
/// named (it got one past the highest, refused from then on).
#[test]
fn a_new_global_layer_after_the_highest_id_can_be_named_again() {
    let sw = Switcher::start(SwitcherConfig {
        name: "GlobalIds".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let top = crate::scene::Item {
        id: crate::scene::MAX_LAYER_ID,
        ..Default::default()
    };
    assert_eq!(
        sw.set_global_layer(top, false).unwrap(),
        crate::scene::MAX_LAYER_ID
    );
    let id = sw
        .set_global_layer(crate::scene::Item::default(), false)
        .unwrap();
    assert!((1..crate::scene::MAX_LAYER_ID).contains(&id), "{id}");
    let again = crate::scene::Item {
        id,
        ..Default::default()
    };
    assert_eq!(sw.set_global_layer(again, false).unwrap(), id);
}

/// A title refused (a picture that can't be read) leaves the title on air its data (bug
/// run 2026-12: its data source was replaced or removed first, and its fields emptied).
#[test]
fn a_refused_title_leaves_the_old_ones_data() {
    use crate::title::{Layer, LayerKind, Text, Title};
    let sw = Switcher::start(SwitcherConfig {
        name: "TitleData".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Names", Source::Title).unwrap();
    let src = crate::data::Source::from_json(&json!({"from": "names.csv"})).unwrap();
    let text = Text {
        text: "{Name}".into(),
        ..Default::default()
    };
    let old = Title {
        data: Some(src.clone()),
        ..Title::text(text, (0.0, 0.75, 1.0, 0.25), None)
    };
    sw.set_title(id, old).unwrap();
    // No picture loader here: the picture can't be read.
    let mut refused = Title {
        data: None,
        ..Default::default()
    };
    refused.layers.push(Layer {
        rect: (0.0, 0.0, 0.2, 0.2),
        kind: LayerKind::Picture {
            file: "missing.png".into(),
            opacity: 1.0,
        },
        visible: true,
    });
    assert!(sw.set_title(id, refused).is_err());
    let data = sw.shared.titling.title_data.lock_ok();
    assert_eq!(data.get(&id).map(|d| &d.source), Some(&src));
}

/// A data source given through the library with a negative or NaN time doesn't end the
/// data thread (it panicked, and every title's data stopped).
#[test]
fn a_data_source_with_bad_times_does_not_end_the_data_thread() {
    use crate::title::{Text, Title};
    let sw = Switcher::start(SwitcherConfig {
        name: "BadTimes".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Scores", Source::Title).unwrap();
    let text = Text {
        text: "{Score}".into(),
        ..Default::default()
    };
    let title = Title {
        data: Some(crate::data::Source {
            feed: String::new(),
            from: "scores.csv".into(),
            format: crate::data::Format::Auto,
            every: f32::NAN,
            advance: -1.0,
        }),
        ..Title::text(text, (0.0, 0.75, 1.0, 0.25), None)
    };
    sw.set_title(id, title).unwrap();
    // A few of its turns (250 ms each).
    std::thread::sleep(Duration::from_millis(800));
    assert!(!sw.data.as_ref().unwrap().is_finished());
}

/// Inputs still heard keep their lanes when the list changes (a reorder, another gone);
/// only the one gone is dropped (all were made again, silent until full).
#[test]
fn inputs_still_heard_keep_their_lanes() {
    let sw = Switcher::start(SwitcherConfig {
        name: "LaneKeep".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let a = sw.add_input("A", Source::Colour(Ycc::BLACK)).unwrap();
    let b = sw.add_input("B", Source::Colour(Ycc::BLACK)).unwrap();
    let inputs = sw.shared.inputs.lock_ok().clone();
    let mixer = Mixer::new(48_000, 2, "follow test");
    let lane_of: fn(&Slot) -> &InputLane = |sl| &sl.sound.preview_lane;
    let latency = |id: u32| {
        inputs[&id]
            .sound
            .preview_lane
            .lock_ok()
            .as_ref()
            .map(|(l, ..)| l.latency_ms())
    };
    let mut from = Vec::new();
    follow(
        &mixer,
        &inputs,
        lane_of,
        vec![(a, 100), (b, 100)],
        &mut from,
    );
    // Marked: a lane made again is back at 100.
    if let Some((l, ..)) = inputs[&a].sound.preview_lane.lock_ok().as_ref() {
        l.set_latency(999);
    }
    follow(
        &mixer,
        &inputs,
        lane_of,
        vec![(b, 100), (a, 100)],
        &mut from,
    );
    assert_eq!(latency(a), Some(999), "kept through a reorder");
    follow(&mixer, &inputs, lane_of, vec![(a, 100)], &mut from);
    assert_eq!(latency(a), Some(999), "kept when another went");
    assert_eq!(latency(b), None, "the one gone dropped");
}

/// The multiview at about 15 fps: 29.97 and 59.94 as 30 and 60 (29.97 drew it every frame).
#[test]
fn the_multiview_runs_at_about_15_fps_at_ntsc_rates_too() {
    for (fps, every) in [
        ((30, 1), 2),
        ((30_000, 1001), 2),
        ((60, 1), 4),
        ((60_000, 1001), 4),
        ((25, 1), 1),
        ((24_000, 1001), 1),
        ((50, 1), 3),
        ((0, 0), 1),
    ] {
        assert_eq!(multiview_every(fps), every, "{fps:?}");
    }
    assert_eq!(multiview_rate((30_000, 1001)), (30_000, 2002));
}

/// An input's delays (§S.28): its picture delay holds its pictures back
/// (shown that much later, by the frame clock, their time moved with them) and its own
/// sound with them; its sound delay above zero holds its sound back further, below zero
/// its pictures instead. The delay of the sound that comes without pictures holds no
/// picture and no input's sound.
#[test]
fn an_inputs_delays_hold_its_pictures_and_its_sound() {
    let sw = Switcher::start(SwitcherConfig {
        name: "SyncHold".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    let slot = sw.slot(id).unwrap();
    let state_delay = || {
        let st = sw.state();
        let d = st["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"].as_u64() == Some(u64::from(id)))
            .unwrap()["delay"]
            .clone();
        (d["picture_ms"].as_i64(), d["sound_ms"].as_i64())
    };
    let sound = || slot.sound.audio_offset_ms.load(Ordering::Relaxed);
    // The sound alone: no picture held.
    sw.input_delays(id, 0, 80).unwrap();
    assert_eq!(sw.input_delays_now(id), Ok((0, 80)));
    assert_eq!((picture_hold_ms(&slot), sound()), (0, 80));
    // Held to their ranges.
    sw.input_delays(id, 9_000, -9_000).unwrap();
    assert_eq!(state_delay(), (Some(2000), Some(-500)));
    assert_eq!((picture_hold_ms(&slot), sound()), (2500, 2000));
    sw.input_delays(id, 0, 9_000).unwrap();
    assert_eq!(state_delay(), (Some(0), Some(2000)));
    // A picture delay: the pictures, and the input's sound with them; a sound delay on
    // top of it.
    sw.input_delays(id, 300, 50).unwrap();
    assert_eq!((picture_hold_ms(&slot), sound()), (300, 350));
    assert_eq!(sound_latency_ms(&slot), SOUND_BUFFER_MS + 350);
    // A desk as its source that has the sound late already: held back that much less, never
    // below nothing, and what is left over said.
    let desk = |us| {
        slot.sound.desk_late_us.store(us, Ordering::Relaxed);
        let l = input_lined_up(&slot);
        let hold = sound_hold(&slot);
        (sound_latency_ms(&slot) - SOUND_BUFFER_MS, hold, l.stamp())
    };
    assert_eq!(desk(20_000), (330, Duration::from_millis(330), 0));
    assert_eq!(desk(400_000), (0, Duration::ZERO, 500_000));
    assert_eq!(desk(0), (350, Duration::from_millis(350), 0));
    // A sound delay below zero: the picture waits instead.
    sw.input_delays(id, 100, -20).unwrap();
    assert_eq!(state_delay(), (Some(100), Some(-20)));
    assert_eq!((picture_hold_ms(&slot), sound()), (120, 100));
    // A picture is not shown as it comes, but 120 ms later, without another coming.
    let is_latest = |f: &Arc<Frame>| {
        slot.pics
            .latest
            .lock_ok()
            .as_ref()
            .is_some_and(|l| Arc::ptr_eq(l, f))
    };
    let white = Arc::new(Frame::solid(320, 180, Ycc::WHITE));
    let t0 = Instant::now();
    store(&slot, white.clone(), Some(1_000_000));
    let shown_at_once = is_latest(&white);
    if t0.elapsed() < Duration::from_millis(100) {
        assert!(!shown_at_once, "held back");
    }
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(5),
        || is_latest(&white)
    ));
    assert!(
        t0.elapsed() >= Duration::from_millis(120),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(
        slot.sound
            .picture_ts
            .load(std::sync::atomic::Ordering::Relaxed),
        1_000_000 + 1_200_000,
        "its time moved with it"
    );
    // The delay of the sound without pictures: no picture held for it, nor this input's
    // sound.
    sw.audio(AudioSource::None, 0.0, 9_000).unwrap();
    assert_eq!(sw.audio_trim().1, 2000);
    assert_eq!(sw.state()["audio"]["delay_ms"].as_i64(), Some(2000));
    assert_eq!((picture_hold_ms(&slot), sound()), (120, 100));
    // At zero a picture is shown as it comes.
    sw.input_delays(id, 0, 0).unwrap();
    let grey = Arc::new(Frame::solid(320, 180, Ycc::from_rgb(90, 90, 90)));
    store(&slot, grey.clone(), None);
    assert!(is_latest(&grey));
    // A long delay made short while a picture waits: the picture is shown by the new
    // delay, not after the old one (the sound already had the new).
    sw.input_delays(id, 2000, 0).unwrap();
    let red = Arc::new(Frame::solid(320, 180, Ycc::from_rgb(200, 0, 0)));
    let t0 = Instant::now();
    store(&slot, red.clone(), None);
    assert_eq!(held_now(&slot).0, 1);
    assert!(held_now(&slot).1 >= red.bytes());
    sw.input_delays(id, 50, 0).unwrap();
    assert!(idn_common::testing::wait_until(
        Duration::from_millis(1500),
        || is_latest(&red)
    ));
    assert!(
        t0.elapsed() < Duration::from_millis(1900),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(held_now(&slot).0, 0);
}

/// An input's hold cut short by the most held (§S.28; a lab check): past 300 pictures the
/// oldest is shown early, and the state says so plainly: the hold asked for and the one
/// reached, what cuts it, the most memory an input may hold; once none has been sent on
/// early for a while, it is over.
#[test]
fn a_hold_cut_short_is_said() {
    let sw = Switcher::start(SwitcherConfig {
        name: "CutShort".into(),
        width: 64,
        height: 36,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    let slot = sw.slot(id).unwrap();
    let delay = || {
        sw.state()["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"].as_u64() == Some(u64::from(id)))
            .unwrap()["delay"]
            .clone()
    };
    sw.input_delays(id, 2000, 0).unwrap();
    let d = delay();
    assert_eq!(
        (d["hold_ms"].as_u64(), d["cut_short"].is_null()),
        (Some(2000), true)
    );
    assert!(d["held_mb_most"].as_f64().unwrap() >= 64.0);
    // 300 pictures fit (within a second: none due yet); the 301st sends the first on.
    let t0 = Instant::now();
    for _ in 0..HELD_MOST {
        store(&slot, Arc::new(Frame::solid(16, 16, Ycc::WHITE)), None);
    }
    assert!(cut_by(&slot).is_none(), "300 held: not cut");
    store(&slot, Arc::new(Frame::solid(16, 16, Ycc::WHITE)), None);
    if t0.elapsed() < Duration::from_millis(1500) {
        assert_eq!(cut_by(&slot), Some(CutBy::Pictures));
        let d = delay();
        assert_eq!(d["cut_short"], "pictures");
        assert!(d["reached_ms"].as_u64().unwrap() < 2000, "{d}");
        assert_eq!(d["held"].as_u64(), Some(HELD_MOST as u64));
        // Not over while pictures are still sent on early.
        cut_over(&slot, Instant::now());
        assert!(cut_by(&slot).is_some());
    }
    // The delay taken back to 0: nothing sent on early from then; after a while, over.
    sw.input_delays(id, 0, 0).unwrap();
    cut_over(&slot, Instant::now() + Duration::from_secs(3));
    assert!(cut_by(&slot).is_none());
    assert!(delay()["cut_short"].is_null());
}

/// The frame clock's setting: `own` keeps it on this machine's clock,
/// said in the state, and frames go on through the change.
#[test]
fn the_frame_clock_setting_is_taken_while_running() {
    let sw = Switcher::start(SwitcherConfig {
        name: "ClockSetting".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(sw.state()["clock"], "auto");
    // (No site clock in a test: it follows its own either way.)
    assert_eq!(sw.state()["clock_source"], "own");
    sw.set_frame_clock(true).unwrap();
    assert!(sw.frame_clock_own());
    assert_eq!(sw.state()["clock"], "own");
    let beat = |sw: &Switcher| sw.shared.clock.frame_beat.alive(Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(1200));
    assert!(beat(&sw), "frames go on");
    sw.set_frame_clock(false).unwrap();
    assert_eq!(sw.state()["clock"], "auto");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(beat(&sw), "frames go on");
}

/// The frame synchroniser's placing (§S.2, frame synchroniser): each picture is shown
/// in the frame a fixed number of frames after its own, however early or late it came
/// before that; the number is raised at once by a picture that needs more, and brought
/// down only after two stretches that would have done with less.
#[test]
fn pictures_are_placed_by_their_time_not_by_when_they_came() {
    const MS: i128 = 1_000_000;
    let frame = |n: i128| n * 1_000_000_000 / 30;
    let mut s = inputs::FrameSync::default();
    s.set_fps_for_test((30, 1));
    // Times 5 ms after the frames' moments; each comes 20 to 40 ms after its time,
    // across a frame's moment: all shown two frames after their own, each in its own.
    let mut shown = Vec::new();
    for n in 100..400i128 {
        let t = frame(n) + 5 * MS + (n % 3 - 1) * MS / 2;
        let came = t + (20 + (n * 7919 % 21)) * MS;
        let (at, changed) = s.place(t, came);
        assert_eq!(
            changed.is_some(),
            n == 100 || changed == Some(2),
            "picture {n}"
        );
        assert!(at >= came, "picture {n}: shown before it came");
        shown.push(at);
    }
    for (k, at) in shown.iter().enumerate() {
        assert_eq!(*at, frame(100 + k as i128 + 2), "picture {k}");
    }
    // One comes 80 ms late: the number goes up at once, and that picture is still shown
    // after it came.
    let t = frame(400) + 5 * MS;
    let (at, changed) = s.place(t, t + 80 * MS);
    assert_eq!(changed, Some(3));
    assert!(at >= t + 80 * MS);
    // Back to 20–40 ms: down again after two stretches, not before.
    let mut downs = Vec::new();
    for n in 401..900i128 {
        let t = frame(n) + 5 * MS;
        if let (_, Some(lag)) = s.place(t, t + (20 + (n * 7919 % 21)) * MS) {
            downs.push((n, lag));
        }
    }
    assert_eq!(downs.len(), 1, "{downs:?}");
    assert!(downs[0].0 >= 401 + 150 && downs[0].1 == 2, "{downs:?}");
    // At 30000/1001 the frames' moments are exact an hour in (no drift from rounding).
    let mut s = inputs::FrameSync::default();
    s.set_fps_for_test((30000, 1001));
    let due = |n: i128| n * 1001 * 1_000_000_000 / 30000;
    for n in 108_000..108_100i128 {
        let (at, _) = s.place(due(n), due(n) + 10 * MS);
        assert_eq!(at, due(n + 1), "frame {n}");
    }
    // Whole frames apart: one frame, or two with one lost; a little off; not a faster
    // or an unrelated rate.
    let ns = |ms: f64| (ms * 1e6) as i128;
    for (apart, whole) in [
        (33.333, true),
        (33.4, true),
        (30.0, true),
        (66.667, true),
        (40.0, false),
        (16.667, false),
        (50.0, false),
        (20.0, false),
    ] {
        assert_eq!(
            inputs::whole_frames_apart(ns(1000.0), ns(1000.0 + apart), (30, 1)),
            whole,
            "{apart} ms"
        );
    }
}

/// An input whose pictures come right at the frames' moments (§S.2, frame synchroniser;
/// a lab check): one just before a frame, the next just after the next. Taken as they
/// come, every second frame showed the picture before again and the one after passed
/// one over; placed by their times, every frame has the next picture.
#[test]
fn placed_by_their_times_every_frame_has_the_next_picture() {
    let sw = Switcher::start(SwitcherConfig {
        name: "FrameSync".into(),
        width: 64,
        height: 36,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    let slot = sw.slot(id).unwrap();
    let inputs = sw.shared.inputs.lock_ok().clone();
    // Frames 100 ms apart (10 a second); picture `i`, of frame `i`'s time, comes 15 ms
    // before frame `i + 1` (even) or after it.
    let period = Duration::from_millis(100);
    let t0 = Instant::now();
    inputs::sync_on_for_test(&slot, t0, (10, 1));
    let until = |t: Instant| std::thread::sleep(t.saturating_duration_since(Instant::now()));
    let pictures: Vec<Arc<Frame>> = (0..30)
        .map(|_| Arc::new(Frame::solid(16, 16, Ycc::WHITE)))
        .collect();
    let mut seen = Vec::new();
    let jitter = Duration::from_millis(15);
    for (i, p) in pictures.iter().enumerate() {
        let frame = t0 + period * (i as u32 + 1);
        let stamp = (period * i as u32).as_nanos() as i64 / 100;
        if i % 2 == 0 {
            until(frame - jitter);
            store(&slot, p.clone(), Some(stamp));
        }
        until(frame);
        release_held(&inputs);
        let latest = slot.pics.latest.lock_ok().clone();
        seen.push(
            pictures
                .iter()
                .position(|q| latest.as_ref().is_some_and(|l| Arc::ptr_eq(l, q))),
        );
        if i % 2 == 1 {
            until(frame + jitter);
            store(&slot, p.clone(), Some(stamp));
        }
    }
    assert_eq!(sw.state()["frame_sync"], true);
    // Each frame shows the picture after the one before.
    for w in seen[6..].windows(2) {
        assert_eq!(w[0].map(|a| a + 1), w[1], "{seen:?}");
    }
    // The wait the frame synchroniser gave a picture is not in its time: no delay was
    // asked for, and the sound held back with it keeps its time too.
    let last = seen.last().copied().flatten().unwrap();
    assert_eq!(
        slot.sound
            .picture_ts
            .load(std::sync::atomic::Ordering::Relaxed),
        (period * last as u32).as_nanos() as i64 / 100,
    );
}

/// Pictures of site times `ts` (ns), picked for a program at `fps`: those kept.
fn picked(ts: &[i128], fps: (u64, u64)) -> Vec<i128> {
    let mut was = None;
    ts.iter()
        .copied()
        .filter(|t| {
            let keep = inputs::on_grid(was, *t, fps);
            was = Some(*t);
            keep
        })
        .collect()
}

/// A source at twice the program's rate, both on the site's time (§S.2, picked by the grid): the picture
/// nearest each frame's moment is kept, the one between passed over, whatever the stamps'
/// small errors and wherever in the run a switcher starts, so two switchers show the
/// same ones.
#[test]
fn a_faster_sources_pictures_are_picked_by_the_sites_grid() {
    const MS: i128 = 1_000_000;
    // 60 a second into 30: a frame is due every 33.33 ms of site time; pictures stamped
    // up to 2 ms early or late of their moments.
    let base: i128 = 1_765_000_000 * 1_000_000_000;
    let base = base - base.rem_euclid(1_000_000_000);
    let jitter = [0, 2, -2, 1, -1, 2, 0, -2, 1, 0, -1, 2];
    let ts: Vec<i128> = (0..120)
        .map(|i| base + i * 1_000_000_000 / 60 + jitter[i as usize % jitter.len()] * MS)
        .collect();
    let kept = picked(&ts, (30, 1));
    // (The first is taken whatever it is.)
    assert_eq!(kept.len(), 60 + usize::from(kept[1] - kept[0] < 20 * MS));
    let even = |t: &i128| ((*t - base + 4 * MS) * 60).div_euclid(1_000_000_000) % 2 == 0;
    assert!(
        kept.iter().skip(1).all(even),
        "the pictures at the frames' moments"
    );
    // Another switcher, started a picture later: the same pictures from its second on.
    let other = picked(&ts[1..], (30, 1));
    assert_eq!(other[1..], kept[kept.len() - (other.len() - 1)..]);
    // A source at the program's rate, or slower: every picture.
    let same: Vec<i128> = (0..50)
        .map(|i| base + 7 * MS + i * 1_000_000_000 / 30)
        .collect();
    assert_eq!(picked(&same, (30, 1)).len(), 50);
    let slow: Vec<i128> = (0..50).map(|i| base + i * 40 * MS).collect();
    assert_eq!(picked(&slow, (30, 1)).len(), 50);
    // 59.94 into 29.97: every other one, steadily.
    let ntsc: Vec<i128> = (0..600)
        .map(|i| base + i * 1_001_000_000_000 / 60_000)
        .collect();
    let kept = picked(&ntsc, (30_000, 1001));
    assert!((299..=301).contains(&kept.len()), "{}", kept.len());
    assert!(kept.windows(2).skip(1).all(|w| w[1] - w[0] > 30 * MS));
    // 60 into 50: not clearly faster, taken as they come.
    let ts: Vec<i128> = (0..600).map(|i| base + i * 1_000_000_000 / 60).collect();
    assert_eq!(picked(&ts, (50, 1)).len(), 600);
    // A source at the program's rate whose stamps move a little: none passed over (two
    // fell in one stretch, and a picture was repeated).
    let moved: Vec<i128> = [169, 499, 834, 1166, 1503, 1831]
        .iter()
        .map(|t| base + t * MS / 10)
        .collect();
    assert_eq!(picked(&moved, (30, 1)).len(), 6);
    // Its time stepped back: the next picture is taken, and the pick goes on from it.
    assert!(inputs::on_grid(Some(base + 500 * MS), base, (30, 1)));
}

/// A mix's luma wipe whose pattern has no picture (an input that isn't here yet) runs as a
/// mix, a following mix's too; by its pattern once that has one.
#[test]
fn a_mixs_luma_wipe_without_its_pattern_is_a_mix() {
    let sw = Switcher::start(SwitcherConfig {
        name: "MixPattern".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let grey = |y: u8| Source::Colour(Ycc(y, 128, 128));
    let program = sw.add_input("A", grey(40)).unwrap();
    let preview = sw.add_input("B", grey(200)).unwrap();
    let pattern = sw.add_input_as("Pattern", Source::Waiting, "late").unwrap();
    let inputs = sw.shared.inputs.lock_ok().clone();
    let picture = |kind: Kind, follow: bool| -> Frame {
        let m = MixState {
            name: "Mix".into(),
            slot: 0,
            width: 160,
            height: 90,
            program: Some(program),
            preview: Some(preview),
            kind,
            duration: 1.0,
            position: 0.25,
            running: true,
            follow,
            dropped: Default::default(),
        };
        let mut drawer = SceneDrawer::default();
        let at = (Instant::now(), (320, 180));
        let (scenes, views) = (BTreeMap::new(), BTreeMap::new());
        let made = if follow {
            match compose_following(&m, &inputs, &scenes, &mut drawer, &views, at) {
                Following::Made(c) => c,
                Following::ToMake(f) => Composed::Owned(f.make(&MixReads::default())),
            }
        } else {
            compose_mix(&m, &inputs, &scenes, &mut drawer, &views, at)
        };
        match made {
            Composed::Shared(f) => (*f).clone(),
            Composed::Owned(f) => f,
        }
    };
    let wipe = |invert: bool| Kind::Luma {
        pattern,
        soft: 0.0,
        invert,
    };
    for follow in [false, true] {
        let mixed = picture(Kind::Mix, follow);
        for invert in [false, true] {
            let same = picture(wipe(invert), follow) == mixed;
            assert!(same, "follow {follow}, invert {invert}");
        }
    }
    store(
        &sw.slot(pattern).unwrap(),
        Arc::new(Frame::solid(320, 180, Ycc::WHITE)),
        None,
    );
    for follow in [false, true] {
        let wiped = picture(wipe(false), follow) != picture(Kind::Mix, follow);
        assert!(wiped, "follow {follow}: not by its pattern");
    }
}

/// An input that can't have its worker's thread leaves the place held for it as it was,
/// with what was set on it: it comes in there at the next try.
#[test]
fn a_place_waits_on_when_its_worker_cannot_start() {
    let sw = Switcher::start(SwitcherConfig {
        name: "NoThread".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let cam = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    let id = sw.add_input_as("Late", Source::Waiting, "late").unwrap();
    sw.input_delays(id, 40, 0).unwrap();
    let delay = || Source::Delay {
        input: cam,
        by_ms: 100,
    };
    let shot = Source::Virtual {
        input: cam,
        view: View::WHOLE,
    };
    for source in [Source::Network("127.0.0.1:9".into()), delay(), shot] {
        let e = sw.add_input_by("Late", source, "late", |_| {
            Err(io::Error::other("no thread"))
        });
        assert!(e.is_err());
        let slot = sw.slot(id).unwrap();
        assert!(slot.waits() && slot.link.input_cfg.get().is_none());
        assert!(!sw.shared.cams.views.lock_ok().contains_key(&id));
    }
    assert_eq!(sw.add_input_as("Late", delay(), "late").unwrap(), id);
    let slot = sw.slot(id).unwrap();
    assert!(!slot.waits() && slot.link.thread.lock_ok().is_some());
    assert_eq!(sw.input_delays_now(id), Ok((40, 0)));
}

/// Two adds for one place at the same moment: the one that comes too late changes nothing of
/// the input the other put there.
#[test]
fn an_add_that_comes_too_late_changes_nothing() {
    let sw = Switcher::start(SwitcherConfig {
        name: "TooLate".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let cam = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
    let id = sw.add_input_as("Late", Source::Waiting, "late").unwrap();
    let shot = Source::Virtual {
        input: cam,
        view: View::WHOLE,
    };
    let e = sw.add_input_by("Late", shot, "late", |run| {
        // (The other add, whole, between this one's look and its end.)
        let first = sw.add_input_as("Late", Source::Colour(Ycc::BLACK), "late");
        assert_eq!(first.unwrap(), id);
        std::thread::Builder::new().spawn(run)
    });
    assert!(e.unwrap_err().to_string().contains("here already"));
    assert!(matches!(sw.slot(id).unwrap().source(), Source::Colour(_)));
    assert!(!sw.shared.cams.views.lock_ok().contains_key(&id));
}

/// A trigger's action leaves the buses, the transition and the fade to black as the same
/// call of the API does, a stinger's swap under way too.
#[test]
fn a_trigger_changes_the_program_as_the_api_does() {
    let sw = Switcher::start(SwitcherConfig {
        name: "TriggerSame".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let [a, b, c] = ["A", "B", "C"].map(|l| sw.add_input(l, Source::Scene).unwrap());
    // Half way by hand, past a stinger's cut point (not running: the clock leaves it so).
    let start = || {
        let mut s = sw.shared.state.lock_ok();
        (s.program, s.preview, s.kind) = (Some(a), Some(b), Kind::Mix);
        (s.position, s.running, s.cut_done) = (0.7, false, true);
        s.ftb = false;
    };
    let now = || {
        let s = sw.shared.state.lock_ok();
        (s.program, s.preview, s.position, s.cut_done, s.ftb)
    };
    type Api = fn(&Switcher, u32) -> Result<(), String>;
    type Look = (Option<u32>, Option<u32>, f32, bool, bool);
    let cases: [(TriggerAction, Api, u32, Look); 5] = [
        (
            TriggerAction::Program(b),
            Switcher::program,
            b,
            (Some(b), Some(a), 0.0, false, false),
        ),
        (
            TriggerAction::Program(c),
            Switcher::program,
            c,
            (Some(c), Some(b), 0.0, false, false),
        ),
        (
            TriggerAction::Preview(c),
            Switcher::preview,
            c,
            (Some(a), Some(c), 0.7, true, false),
        ),
        (
            TriggerAction::Cut,
            |sw, _| sw.cut(),
            0,
            (Some(a), Some(b), 0.0, false, false),
        ),
        (
            TriggerAction::Ftb { on: true },
            |sw, _| sw.ftb(),
            0,
            (Some(a), Some(b), 0.7, true, true),
        ),
    ];
    for (k, (action, api, id, want)) in cases.iter().enumerate() {
        start();
        fire(&sw.shared, action);
        assert_eq!(now(), *want, "the trigger, case {k}");
        start();
        api(&sw, *id).unwrap();
        assert_eq!(now(), *want, "the API, case {k}");
    }
    // Asked to be on, it stays on.
    fire(&sw.shared, &TriggerAction::Ftb { on: true });
    assert!(now().4);
}

/// The program's sound card opens and closes with its lock free, so the state answers
/// meanwhile; one that won't open is refused and leaves the sound as it was.
#[cfg(feature = "card")]
#[test]
fn the_state_answers_while_a_sound_card_opens() {
    let sw = Switcher::start(SwitcherConfig {
        name: "CardOpens".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        ..Default::default()
    })
    .unwrap();
    let source = AudioSource::Card {
        device: Some("no such card".into()),
        first: 0,
    };
    let asked = std::cell::Cell::new(0);
    let change = sw.shared.sound.card_change.lock_ok();
    let e = sw
        .program_card(&source, 0, |device, first, _lane| {
            assert_eq!((device.as_deref(), first), (Some("no such card"), 0));
            assert!(sw.shared.sound.card.try_lock().is_ok(), "the lock is free");
            assert!(sw.state()["audio"]["card"].is_null());
            asked.set(asked.get() + 1);
            Err("it hangs".into())
        })
        .unwrap_err();
    drop(change);
    assert_eq!((e.as_str(), asked.get()), ("it hangs", 1));
    assert!(sw.shared.sound.card.lock_ok().is_none());
}

/// The preview and the multiview, on but with nobody taking them, are made once and then
/// rest; a receiver that comes has its picture soon after asking for it (at the next one
/// due: the time allowed is an unoptimised build's).
#[test]
fn preview_and_multiview_rest_until_a_receiver_comes() {
    let sw = Switcher::start(SwitcherConfig {
        name: "RestingViews".into(),
        width: 320,
        height: 180,
        fps: (30, 1),
        mdns: Some(false),
        gpu: false,
        preview_output: true,
        multiview_output: true,
        ..Default::default()
    })
    .unwrap();
    let sh = &sw.shared;
    let preview = sh.outs.preview_out.as_deref().unwrap();
    let previews = || preview.stats().submitted;
    let drawn = || sh.mv.multiview.lock_ok().0;
    let end = Instant::now() + Duration::from_secs(20);
    while previews() == 0 || drawn() == 0 {
        assert!(Instant::now() < end, "the first ones are always made");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    let rested = (previews(), drawn());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((previews(), drawn()), rested, "made for nobody");
    // (Its inputs stay wanted, and no old picture is there for the API.)
    assert!(super::views::multiview_wanted(sh));
    assert!(sh.mv.multiview.lock_ok().1.is_none());

    let multiview = sh.mv.multiview_out.lock_ok().clone().unwrap();
    for out in [preview, &*multiview] {
        let input = Input::open(InputConfig::new(&format!("127.0.0.1:{}", out.port()))).unwrap();
        let (end, mut asked) = (Instant::now() + Duration::from_secs(20), None);
        loop {
            assert!(Instant::now() < end, "{}: no picture", out.name());
            if out.pictures_taken() {
                asked.get_or_insert_with(Instant::now);
            }
            if let Some(InputEvent::Video(_)) = input.recv(Duration::from_millis(5)) {
                break;
            }
        }
        let waited = asked.map_or(Duration::ZERO, |t: Instant| t.elapsed());
        assert!(
            waited < Duration::from_secs(2),
            "{}: {waited:?}",
            out.name()
        );
    }
    drop(multiview);
}
