use super::{
    DEEP_AGAIN, Depth, EightBit, EncodeState, Encoding, PLAIN_LEFT_OUT, TenBit,
    drop_picture_keep_sound, fit, gap_to_fill, silence_len,
};
use crate::gateway::picture::Picture;
use crate::gateway::{State, StreamSettings, testing};
use idn_open_protocol::api::TappedFrame;
use idn_open_protocol::codec::{Encoded, VideoEncoder};
use idn_open_protocol::color::{ColorConfig, Transfer};
use idn_open_protocol::shq::{Fourcc, Plane, Plane16};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// A 4 × 2 picture with two channels of sound and a caption byte.
fn frame() -> TappedFrame {
    let plane = |width| Plane {
        width,
        height: 2,
        data: vec![128; width * 2],
    };
    let planes = Arc::new(vec![plane(4), plane(2), plane(2)]);
    let mut f = TappedFrame::picture(Fourcc::Shq2, 4, 2, planes, (30, 1), 7, 9)
        .with_audio(vec![vec![0.25; 1600], vec![-0.25; 1600]], 96_000);
    f.captions = vec![0xfc];
    f
}

/// A picture dropped from a group's queue (the encoder behind) keeps its sound, its
/// rate and its times; a frame shared with another group is left as it is for that
/// group (one frame shared by every group).
#[test]
fn a_dropped_picture_keeps_its_sound_and_spares_other_groups() {
    // Only this group has it: changed in place.
    let mut only = Arc::new(Picture::from(frame()));
    drop_picture_keep_sound(&mut only);
    assert!(only.planes.is_empty());
    assert_eq!(only.width, 0);
    assert_eq!(only.audio, frame().audio);
    assert_eq!(only.sample_rate, 96_000);
    assert_eq!((only.timecode, only.timestamp), (7, 9));

    // Shared: this group's entry becomes the sound alone; the other's keeps its
    // picture.
    let other = Arc::new(Picture::from(frame()));
    let mut mine = other.clone();
    drop_picture_keep_sound(&mut mine);
    assert!(!Arc::ptr_eq(&mine, &other));
    assert!(mine.planes.is_empty());
    assert_eq!(mine.width, 0);
    assert_eq!(mine.audio, frame().audio);
    assert_eq!(mine.sample_rate, 96_000);
    assert_eq!(mine.frame_rate, (30, 1));
    assert_eq!((mine.timecode, mine.timestamp), (7, 9));
    assert_eq!(other.planes.len(), 3);
    assert_eq!(other.width, 4);
    assert_eq!(other.captions, [0xfc]);
}

/// 8 bits: the side is chosen by the first open; a GPU's encoder gives way to the
/// CPU's after three encode errors in a row (they last across reopens, a picture
/// encoded clears them), only where the CPU's may be used; once on the CPU, kept.
#[test]
fn the_8_bit_encoder_falls_back_to_the_cpu() {
    let mut e = Encoding::new();
    assert_eq!(e.eight_bit, EightBit::NotOpened);
    assert_eq!(e.side(false), crate::Side::Any);
    assert!(e.may_open_on_gpu(false));
    // An error before anything opened changes nothing.
    assert!(!e.eight_bit_encode_failed(true));
    assert_eq!(e.eight_bit, EightBit::NotOpened);

    e.opened(false, false);
    e.installed(false);
    assert_eq!(e.eight_bit, EightBit::Gpu { errors: 0 });
    assert!(!e.open_is_hdr());
    assert_eq!(e.side(true), crate::Side::Gpu, "a new rate: the GPU alone");
    assert!(!e.eight_bit_encode_failed(true));
    assert!(!e.eight_bit_encode_failed(true));
    e.eight_bit_encoded(false);
    assert_eq!(e.eight_bit, EightBit::Gpu { errors: 2 }, "a picture held");
    e.eight_bit_encoded(true);
    assert_eq!(e.eight_bit, EightBit::Gpu { errors: 0 });
    assert!(!e.eight_bit_encode_failed(true));
    // Reopened on the GPU after an error: its errors kept.
    e.opened(false, false);
    assert!(!e.eight_bit_encode_failed(true));
    assert_eq!(e.eight_bit, EightBit::Gpu { errors: 2 });

    // Where the CPU's encoder may not be used: the GPU's, still counting.
    let mut no_cpu = e;
    assert!(!no_cpu.eight_bit_encode_failed(false));
    assert_eq!(no_cpu.eight_bit, EightBit::Gpu { errors: 3 });

    assert!(e.eight_bit_encode_failed(true));
    assert!(e.on_cpu());
    assert_eq!(
        (e.side(false), e.side(true)),
        (crate::Side::Cpu, crate::Side::Cpu)
    );
    assert!(!e.may_open_on_gpu(false));
    // Kept there: errors and a picture encoded change nothing.
    assert!(!e.eight_bit_encode_failed(true));
    e.eight_bit_encoded(true);
    e.opened(false, true);
    assert_eq!(e.eight_bit, EightBit::Cpu);
}

/// 10 bits: three encode errors in a row, or a failed open, and 8 bits for good;
/// packets out clear the errors, a picture held doesn't. A 10-bit open leaves the
/// 8-bit side as it was.
#[test]
fn the_10_bit_encoder_falls_back_to_8_bits() {
    let mut e = Encoding::new();
    assert!(e.ten_bit_allowed());
    e.opened(true, false);
    e.installed(true);
    assert!(e.open_is_hdr());
    assert_eq!(e.eight_bit, EightBit::NotOpened);
    assert!(!e.ten_bit_encode_failed());
    assert!(!e.ten_bit_encode_failed());
    e.ten_bit_encoded(false);
    assert_eq!(e.ten_bit, TenBit::Allowed { errors: 2 });
    e.ten_bit_encoded(true);
    assert_eq!(e.ten_bit, TenBit::Allowed { errors: 0 });
    assert!(!e.ten_bit_encode_failed());
    assert!(!e.ten_bit_encode_failed());
    assert!(e.ten_bit_encode_failed());
    assert!(!e.ten_bit_allowed());
    e.ten_bit_encoded(true);
    assert_eq!(e.ten_bit, TenBit::Failed, "for good");
    // An 8-bit encoder in its place.
    e.opened(false, true);
    e.installed(false);
    assert!(!e.open_is_hdr() && e.on_cpu());

    let mut e = Encoding::new();
    e.ten_bit_open_failed();
    assert!(!e.ten_bit_allowed());
    assert_eq!(e.eight_bit, EightBit::NotOpened);
}

/// A few pictures without 16-bit planes are left out of an HDR stream; more take it to 8
/// bits, and it goes back to 10 once pictures with them come again.
#[test]
fn an_hdr_stream_comes_back_after_pictures_without_16_bits() {
    let mut e = Encoding::new();
    e.installed(true);
    for _ in 0..3 {
        for _ in 0..PLAIN_LEFT_OUT {
            assert_eq!(e.depth(false, true), Depth::Drop);
        }
        assert_eq!(e.depth(true, true), Depth::Keep, "counted in a row");
    }
    for _ in 0..PLAIN_LEFT_OUT {
        assert_eq!(e.depth(false, true), Depth::Drop);
    }
    assert_eq!(e.depth(false, true), Depth::Reopen);
    e.installed(false);
    assert_eq!(e.depth(false, true), Depth::Keep);
    for _ in 1..DEEP_AGAIN {
        assert_eq!(e.depth(true, true), Depth::Keep);
    }
    // (Not where the output isn't encoded in 10 bits, or none can be.)
    let (mut sdr, mut failed) = (e, e);
    assert_eq!(sdr.depth(true, false), Depth::Keep);
    failed.ten_bit_open_failed();
    assert_eq!(failed.depth(true, true), Depth::Keep);
    assert_eq!(e.depth(true, true), Depth::Reopen);

    // In the group: the picture goes no further, the encoder stays.
    let g = testing::group(Vec::new());
    let mut st = EncodeState::new(1);
    st.enc.installed(true);
    st.venc = Some((Box::new(Fake { works: true }), (4, 2), 6_000_000));
    let ff = crate::Ffmpeg::probe();
    assert!(!g.open_video(&ff, &mut st, &frame(), (4, 2)));
    assert!(st.venc.is_some() && st.enc.open_is_hdr());
}

/// Pictures in other colours than the encoder was opened for: a few are left out where they are
/// of another transfer (an SDR picture never goes into a PQ video), encoded where only the rest
/// differs; more open the encoder again.
#[test]
fn other_colours_get_an_encoder_of_their_own() {
    for (same_transfer, meanwhile) in [(false, Depth::Drop), (true, Depth::Keep)] {
        let mut e = Encoding::new();
        for _ in 0..3 {
            for _ in 0..PLAIN_LEFT_OUT {
                assert_eq!(e.colours(false, same_transfer), meanwhile);
            }
            assert_eq!(e.colours(true, true), Depth::Keep, "counted in a row");
        }
        for _ in 0..PLAIN_LEFT_OUT {
            assert_eq!(e.colours(false, same_transfer), meanwhile);
        }
        assert_eq!(e.colours(false, same_transfer), Depth::Reopen);
    }

    // In the group, with an encoder of 10 bits open in `colour`.
    let g = testing::group(Vec::new());
    let ff = crate::Ffmpeg::probe();
    let open = |colour| {
        let mut st = EncodeState::new(1);
        st.enc.installed(true);
        st.colour = Some(colour);
        st.venc = Some((Box::new(Fake { works: true }), (4, 2), 6_000_000));
        st
    };
    let mut deep = frame();
    let sixteen = |p: &Plane| Plane16 {
        width: p.width,
        height: p.height,
        data: p.data.iter().map(|&v| u16::from(v) << 8).collect(),
    };
    deep.precise = Some(Arc::new(frame().planes.iter().map(sixteen).collect()));
    let pq = ColorConfig {
        transfer: Transfer::Pq,
        ..Default::default()
    };
    // SDR pictures above 8 bits, a PQ video: left out, the encoder kept.
    let mut st = open(pq);
    for _ in 0..PLAIN_LEFT_OUT {
        assert!(!g.open_video(&ff, &mut st, &deep, (4, 2)));
    }
    assert!(st.venc.is_some());
    // An SDR video of 10 bits takes them, and 8-bit ones between them.
    let mut st = open(ColorConfig::default());
    for f in [&deep, &frame(), &deep] {
        assert!(g.open_video(&ff, &mut st, f, (4, 2)));
    }
    assert!(st.venc.is_some() && st.enc.open_is_hdr());
}

/// An HDR picture never goes to the GPU encoder path: no encoder opened on the GPU
/// for 10 bits, and none drawn into on the GPU (it isn't tone-mapped there).
#[test]
fn hdr_pictures_never_take_the_gpu_path() {
    let mut e = Encoding::new();
    assert!(!e.may_open_on_gpu(true));
    assert!(e.may_open_on_gpu(false));
    e.opened(false, false);
    assert!(!e.may_open_on_gpu(true));
    assert!(!Encoding::may_draw_on_gpu(true));
    assert!(Encoding::may_draw_on_gpu(false));
}

/// Failures in a row, opens and encodes alike, count until a picture comes out: an encoder
/// that opens and then fails on every picture is no encoder either.
#[test]
fn failures_are_counted_until_a_picture_comes_out() {
    let mut e = Encoding::new();
    assert!(!e.failed());
    e.opened(false, true);
    assert!(!e.failed());
    e.opened(false, true);
    assert!(e.failed());
    assert!(e.failed());
    assert!(e.picture_out(), "the trouble is over");
    assert!(!e.picture_out());
    assert!(!e.failed());
    // The GPU's encoder given up for the CPU's: that one has its own tries.
    let mut e = Encoding::new();
    e.opened(false, false);
    for _ in 0..2 {
        assert!(!e.eight_bit_encode_failed(true));
        assert!(!e.failed());
    }
    assert!(e.eight_bit_encode_failed(true));
    assert!(!e.failed());
}

/// A video encoder that fails on every picture, or gives one out for each.
struct Fake {
    works: bool,
}

impl VideoEncoder for Fake {
    fn encode(
        &mut self,
        _planes: &[Plane],
        _layout: Fourcc,
        pts: i64,
        _force_keyframe: bool,
    ) -> std::io::Result<Vec<Encoded>> {
        if !self.works {
            return Err(std::io::Error::other("the GPU is gone"));
        }
        Ok(vec![Encoded {
            data: vec![1],
            keyframe: true,
            extra: Vec::new(),
            pts: Some(pts),
        }])
    }
}

/// A live recording whose encoder is lost says so, and is live again with the first
/// picture; an ended one keeps its own state. The encoder is opened again after a wait, not
/// for each picture.
#[test]
fn a_live_recording_without_an_encoder_isnt_shown_live() {
    let settings = StreamSettings::default();
    let live = testing::recording("/nowhere/a.mp4".into(), &settings);
    let failed = testing::recording("/nowhere/b.mp4".into(), &settings);
    live.set(State::Live);
    failed.set(State::Failed("the disk is full".into()));
    let g = testing::group(vec![live.clone(), failed.clone()]);
    let mut st = EncodeState::new(1);
    let picture = |st: &mut EncodeState, works: bool| {
        st.enc.opened(false, true);
        st.venc = Some((Box::new(Fake { works }), (4, 2), 6_000_000));
        g.encode_picture(st, &frame().into(), (4, 2), 0, true);
    };
    for _ in 0..2 {
        picture(&mut st, false);
        assert!(st.venc.is_none(), "to be opened again");
        assert!(st.retry_at.is_none(), "at once, the first times");
        assert_eq!(live.status().state, State::Live);
    }
    picture(&mut st, false);
    assert_eq!(live.status().state, State::Retrying("no encoder".into()));
    assert!(st.retry_at.is_some_and(|t| t > Instant::now()));
    // Its own connection's changes meanwhile don't hide it.
    live.set(State::Connecting);
    assert_eq!(live.status().state, State::Retrying("no encoder".into()));
    live.set(State::Live);
    assert_eq!(
        failed.status().state,
        State::Failed("the disk is full".into())
    );
    picture(&mut st, true);
    assert_eq!(live.status().state, State::Live);
    assert!(st.retry_at.is_none());
}

/// Pictures whose stamps step back (the site clock came or went) carry the output's
/// time on a picture after the last one, not squeezed into a few ms; a small step back
/// and sound alone, however far behind, move nothing.
#[test]
fn a_step_back_in_the_stamps_carries_the_time_on() {
    let mut st = EncodeState::new(1);
    let at = |ts: i64| {
        let mut f = frame();
        f.timestamp = ts;
        f
    };
    let s = 10_000_000i64; // a second, in 100 ns
    let period = s / 30;
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    assert_eq!(st.origin(&at(5 * s), false, now), 5 * s);
    assert_eq!(st.origin(&at(6 * s), false, later), 5 * s);
    // 2 s back: this picture comes a picture after the last (1 s in).
    let t0 = st.origin(&at(4 * s), false, later);
    assert_eq!(4 * s - t0, s + period);
    // The new clock's time goes on from there.
    assert_eq!(st.origin(&at(4 * s + period), false, later), t0);
    // 20 ms back: left alone (the pts rule keeps it rising).
    assert_eq!(st.origin(&at(4 * s + period - 200_000), false, later), t0);
    // Sound alone, 3 s behind: left alone.
    let mut sound = at(s);
    sound.planes = Default::default();
    assert_eq!(st.origin(&sound, false, later), t0);
    assert_eq!(st.origin(&at(4 * s + 2 * period), false, later), t0);
}

/// Stamps stepping forward: a jump of the clock is taken out,
/// whatever the setting; a stop of an output whose sound was coming is taken out
/// with `cut_stops`, and kept without it; the pauses of an output without sound (a
/// still sent when it changes) are kept; sound that comes first after a jump moves
/// the time, and the picture after it nothing more.
#[test]
fn a_step_forward_in_the_stamps_is_taken_out() {
    let s = 10_000_000i64;
    let period = s / 30;
    let at = |ts: i64, sound: bool| {
        let mut f = frame();
        f.timestamp = ts;
        f.audio = if sound {
            idn_open_protocol::api::Samples::share(vec![vec![0.0; 480]; 2])
        } else {
            Vec::new()
        };
        f
    };
    let now = Instant::now();
    let after = |ms: u64| now + Duration::from_millis(ms);

    // The clock jumps 40 s ahead between two pictures a period apart: no hole, and
    // only what passed here is kept (off and on alike; no sound here).
    for cut in [false, true] {
        let mut st = EncodeState::new(1);
        assert_eq!(st.origin(&at(5 * s, false), cut, now), 5 * s);
        let t0 = st.origin(&at(45 * s, false), cut, after(33));
        assert_eq!(45 * s - t0, period, "a picture on: what passed here");
        assert!(st.realign, "the sound lined up afresh");
        assert_eq!(st.origin(&at(45 * s + period, false), cut, after(66)), t0);
    }

    // A jump of 40 s over a real 2 s without pictures: the 2 s kept.
    let mut st = EncodeState::new(1);
    st.origin(&at(5 * s, false), false, now);
    let t0 = st.origin(&at(47 * s, false), false, after(2000));
    assert_eq!(47 * s - t0, 2 * s);

    // An output with sound stops for 3 s and comes back: taken out with the setting.
    let mut st = EncodeState::new(1);
    st.origin(&at(5 * s, true), true, now);
    let t0 = st.origin(&at(8 * s, true), true, after(3000));
    assert_eq!(8 * s - t0, period, "a picture after the last");
    // Without the setting: kept.
    let mut st = EncodeState::new(1);
    st.origin(&at(5 * s, true), false, now);
    assert_eq!(st.origin(&at(8 * s, true), false, after(3000)), 5 * s);

    // Without sound, a still sent 3 s after the last: its pause kept.
    let mut st = EncodeState::new(1);
    st.origin(&at(5 * s, false), true, now);
    assert_eq!(st.origin(&at(8 * s, false), true, after(3000)), 5 * s);
    // And under half a second, nothing is looked at.
    assert_eq!(
        st.origin(&at(8 * s + 4_000_000, false), true, after(3000)),
        5 * s
    );

    // Sound whose pictures stopped keeps the time running: no stretch to take out.
    let mut st = EncodeState::new(1);
    st.origin(&at(5 * s, true), true, now);
    let mut sound = at(5 * s + 4_000_000, true);
    sound.planes = Default::default();
    assert_eq!(st.origin(&sound, true, after(400)), 5 * s);
    assert_eq!(
        st.origin(&at(5 * s + 8_000_000, true), true, after(800)),
        5 * s
    );

    // After a jump the sound comes first: it moves the time, the picture after it
    // nothing more.
    let mut st = EncodeState::new(1);
    st.origin(&at(5 * s, false), false, now);
    let mut sound = at(45 * s, true);
    sound.planes = Default::default();
    let t0 = st.origin(&sound, false, after(33));
    assert_eq!(45 * s - t0, period);
    assert_eq!(
        st.origin(&at(45 * s + 100_000, false), false, after(34)),
        t0
    );
}

/// The pictures stand still while the sound goes on: a frame clock's stall, whose sound comes
/// in one block stamped from its start, before the next picture. Whatever its length no step
/// of the pictures' alone is taken out; of a stall longer than the sound kept, what neither has
/// is, from both alike.
#[test]
fn a_stall_of_the_pictures_keeps_them_with_the_sound() {
    let ms = 10_000i64;
    let s = 1000 * ms;
    // The sound is stamped this much before its picture, as a switcher's is.
    let early = 35 * ms;
    let sound = |ts: i64, length: i64| {
        let mut f = frame();
        (f.planes, f.timestamp, f.sample_rate) = (Default::default(), ts, 48_000);
        let n = (length * 48_000 / s) as usize;
        f.audio = idn_open_protocol::api::Samples::share(vec![vec![0.0; n]; 2]);
        f
    };
    let picture = |ts: i64| {
        let mut f = frame();
        (f.audio, f.timestamp) = (Vec::new(), ts);
        f
    };
    let now = Instant::now();
    for (stall, cut) in [
        (100, 0),
        (300, 0),
        (510, 0),
        (700, 0),
        (1000, 0),
        (1400, 0),
        (3000, 1960),
    ] {
        let mut st = EncodeState::new(1);
        let mut t0 = 0;
        for k in 0..10 {
            let ts = 5 * s + k * 40 * ms;
            st.origin(&sound(ts - early, 40 * ms), true, now);
            t0 = st.origin(&picture(ts), true, now);
        }
        assert_eq!(t0, 5 * s - early);
        let last = 5 * s + 360 * ms;
        // The next picture comes `stall` later than it should, with what was heard meanwhile (a
        // second of it at most) and its own sound.
        let ts = last + (40 + stall) * ms;
        let kept = stall.min(1000) * ms;
        let later = now + Duration::from_millis(400 + stall as u64);
        let of_sound = st.origin(&sound(ts - early - kept, kept + 40 * ms), true, later);
        let of_picture = st.origin(&picture(ts), true, later);
        assert_eq!(of_sound, of_picture, "{stall} ms: apart");
        assert!(
            (of_picture - t0 - cut * ms).abs() <= early,
            "{stall} ms: {} ms taken out",
            (of_picture - t0) / ms
        );
        // And nothing more after it.
        let ts = ts + 40 * ms;
        assert_eq!(
            st.origin(&sound(ts - early, 40 * ms), true, later),
            of_picture
        );
        assert_eq!(st.origin(&picture(ts), true, later), of_picture);
    }
}

/// Odd sizes go to an encoder rounded down to even (4:2:0 takes no odd size).
#[test]
fn odd_sizes_round_down_to_even() {
    assert_eq!(fit(1921, 1081, None), (1920, 1080));
    assert_eq!(fit(1280, 720, None), (1280, 720));
    assert_eq!(fit(1, 1, None), (0, 0));
}

/// A picture inside a largest size: its shape kept, never larger but for an encoder's
/// smallest side (16), even.
#[test]
fn sizes_fit_inside_a_limit() {
    for ((w, h), max, want) in [
        ((1920, 1080), (1280, 720), (1280, 720)),
        ((1080, 1920), (1920, 1080), (608, 1080)),
        ((1366, 768), (1280, 720), (1280, 720)),
        ((721, 481), (1920, 1080), (720, 480)),
        ((100, 8), (50, 50), (50, 16)),
        ((10, 10), (50, 50), (16, 16)),
    ] {
        assert_eq!(fit(w, h, Some(max)), want, "{w}x{h} in {max:?}");
    }
    // No limit: no smallest side either.
    assert_eq!(fit(10, 10, None), (10, 10));
}

/// Silence for pictures at 59.94 a second keeps to their timestamps over an hour
/// (truncated blocks fell 48 samples a second behind).
/// The second before silence stands in is filled, not jumped (a lab check).
#[test]
fn the_second_before_silence_is_silence_too() {
    let rate = 48_000;
    // A second and a picture behind the silence's time: all of it filled.
    assert_eq!(gap_to_fill(true, -49_600, rate), 49_600);
    // In step, within the timestamps' jitter, or ahead: nothing.
    assert_eq!(gap_to_fill(true, -4_800, rate), 0);
    assert_eq!(gap_to_fill(true, 0, rate), 0);
    assert_eq!(gap_to_fill(true, 2_000, rate), 0);
    // Not lined up yet (a source with no sound at all), or far off: a jump as before.
    assert_eq!(gap_to_fill(false, -49_600, rate), 0);
    assert_eq!(gap_to_fill(true, -200_000, rate), 0);
    // With it filled the picture's own silence follows in step.
    let missed = gap_to_fill(true, -49_600, rate) as i64;
    assert_eq!(silence_len(rate, 30.0, -49_600 + missed), 1600);
}

#[test]
fn silence_keeps_to_the_pictures_timestamps() {
    let rate = 48_000u32;
    let fps = 60_000.0 / 1001.0;
    // The encoder's sample clock: where the next sample goes.
    let mut clock = 0i64;
    for k in 0..(60 * 60 * 60) {
        // The picture's timestamp in samples, as `encode_audio` works it out.
        let pts = k as i64 * rate as i64 * 1001 / 60_000;
        clock += silence_len(rate, fps, clock - pts) as i64;
        let next = (k + 1) as i64 * rate as i64 * 1001 / 60_000;
        assert!((clock - next).abs() <= 1, "picture {k}: {}", clock - next);
    }
    // Far ahead: none; far behind: at most two pictures' worth.
    assert_eq!(silence_len(rate, fps, 5_000), 0);
    assert_eq!(silence_len(rate, fps, -5_000), 1602);
}

/// The sound track starts with the first picture though its sound comes later: the clock
/// is at that picture's time, every track's, for the sound to be preceded by silence.
#[test]
fn the_sound_track_starts_with_the_first_picture() {
    let g = testing::group(Vec::new());
    let mut st = EncodeState::new(2);
    let mut f = frame();
    f.audio = Vec::new();
    f.timestamp = 50_000_000;
    let t0 = st.origin(&f, false, Instant::now());
    g.open_sound_early(&mut st, &f, t0, 48_000);
    let Some(first) = st.aenc.as_ref() else {
        idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
        return;
    };
    // Sound (or silence) 0.9 s later is that far behind: all of it is filled.
    let at = 48_000 * 9 / 10;
    for a in std::iter::once(first).chain(&st.extra) {
        assert!(a.synced());
        assert_eq!(a.drift(at), -at);
        assert_eq!(gap_to_fill(a.synced(), a.drift(at), 48_000), at as usize);
    }
    // The sound itself, then: in step with its timestamp.
    let mut later = frame().with_audio(vec![vec![0.25; 480]; 2], 48_000);
    later.timestamp = f.timestamp + 9_000_000;
    let sound = g.to_48k(&mut st, &later);
    assert!(g.encode_audio(&mut st, &later, &sound, t0, Instant::now(), 48_000));
    for a in st.aenc.iter().chain(&st.extra) {
        assert_eq!(a.drift(at + 480), 0);
    }
}

/// Sound that began before the first picture and comes after it: what is from before the
/// picture is left out, whole blocks of it too, and the rest is in its place from its first
/// sample, every track's, with nothing to be brought back.
#[test]
fn sound_from_before_the_first_picture_is_in_its_place() {
    let ms = 10_000i64;
    for early in [0, 5, 10, 33, 40, 95, 150, 250] {
        let g = testing::group(Vec::new());
        let mut st = EncodeState::new(2);
        let mut f = frame();
        f.audio = Vec::new();
        f.timestamp = 5000 * ms;
        let now = Instant::now();
        let t0 = st.origin(&f, false, now);
        g.open_sound_early(&mut st, &f, t0, 48_000);
        if st.aenc.is_none() {
            idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
            return;
        }
        for k in 0..40 {
            let from = k * 10 - early;
            let at = f.timestamp + from * ms;
            let block = TappedFrame::sound(vec![vec![0.25f32; 480]; 4], 48_000, (30, 1), at, at);
            assert_eq!(st.origin(&block, false, now), t0);
            let sound = g.to_48k(&mut st, &block);
            assert!(g.encode_audio(&mut st, &block, &sound, t0, now, 48_000));
            let end = (from + 10).max(0) * 48;
            for a in st.aenc.iter().chain(&st.extra) {
                assert_eq!(a.drift(end), 0, "{early} ms early, block {k}");
            }
            assert_eq!(st.easing.owed_us(48_000), 0);
        }
    }
}

/// A block of 480 samples at 48 kHz in four channels, numbered `first` at the clock's time;
/// its own stamp says nothing.
fn numbered_block(first: i64) -> TappedFrame {
    use idn_sound::time::{Account, Clock};
    TappedFrame::sound(vec![vec![0.25f32; 480]; 4], 48_000, (30, 1), 0, 0)
        .with_account(Some(Account::taken(first, 48_000, Clock::Site(7))))
}

/// Numbered sound goes where its numbers say, every track's, whatever its stamp: a gap is
/// filled to the sample, a block that came already is left out, and a hole too long to fill
/// is jumped. Sound without a number after it is lined up by its stamp again.
#[test]
fn numbered_sound_goes_by_its_numbers() {
    let g = testing::group(Vec::new());
    let mut st = EncodeState::new(2);
    // An output that starts with a sample's own moment, some 50 years after 1970.
    let t0 = 1_600_000_000 * 10_000_000;
    let start = super::numbered::number_at(t0, 48_000);
    let mut at = |first: i64, end: i64| {
        let f = numbered_block(start + first);
        let sound = g.to_48k(&mut st, &f);
        assert_eq!(sound.first, Some(start + first));
        if !g.encode_audio(&mut st, &f, &sound, t0, Instant::now(), 48_000) {
            return false;
        }
        for a in st.aenc.iter().chain(&st.extra) {
            assert_eq!(a.next_in(), Some(end), "after the block at {first}");
        }
        true
    };
    if !at(0, 480) {
        idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
        return;
    }
    at(480, 960);
    at(960 + 77, 1_517); // 77 missing
    at(960 + 77, 1_517); // again
    at(1_400, 1_880); // 117 of it there
    at(1_880 + 48_000 * 10, 1_880 + 48_000 * 10 + 480); // 10 s missing
    let end = 1_880 + 48_000 * 10 + 480;
    // By its stamp, 10 ms after that.
    let stamp = t0 + (end + 480) * 10_000_000 / 48_000;
    let plain = TappedFrame::sound(vec![vec![0.25f32; 480]; 4], 48_000, (30, 1), 0, stamp);
    let sound = g.to_48k(&mut st, &plain);
    assert_eq!((sound.first, sound.shift), (None, 0));
    assert!(g.encode_audio(&mut st, &plain, &sound, t0, Instant::now(), 48_000));
    let next = st.aenc.as_ref().and_then(|a| a.next_in()).expect("begun");
    assert!((next - (end + 960)).abs() <= 1, "{next}");
}

/// What is wrong with a source's sound for a while: from `from` to `to` (ms since the
/// start) its numbers are off by `number` and its stamps by `stamp` (ms).
#[derive(Clone, Copy)]
struct Wrong {
    from: i64,
    to: i64,
    number: i64,
    stamp: i64,
}

/// How a recording of a source goes.
struct Taken {
    /// The silence and holes in the sound, ms, and where the track ends.
    missing: i64,
    end: i64,
    left_out: u64,
    moved: u32,
}

/// `seconds` of a source in pretend time, blocks of 10 ms at 48 kHz and 25 pictures a second
/// until `pictures_to` (ms). The pictures' stamps are off as `stamp` is where
/// `pictures_too`. At each block that is written, sound and picture of one moment have one
/// time in the output. `None`: no AAC encoder here.
fn record(seconds: i64, pictures_to: i64, wrong: Wrong, pictures_too: bool) -> Option<Taken> {
    use idn_sound::time::{Account, Clock};
    let g = testing::group(Vec::new());
    let mut st = EncodeState::new(1);
    let base = 1_600_000_000 * 10_000_000i64;
    let start = super::numbered::number_at(base, 48_000);
    let zero = Instant::now();
    let mut missing = 0;
    let mut before: Option<i64> = None;
    for ms in (0..seconds * 1_000).step_by(10) {
        let now = zero + Duration::from_millis(ms as u64);
        let is_wrong = (wrong.from..wrong.to).contains(&ms);
        let (number, stamp) = if is_wrong {
            (wrong.number, wrong.stamp)
        } else {
            (0, 0)
        };
        let of_pictures = base + (ms + if pictures_too { stamp } else { 0 }) * 10_000;
        if ms % 40 == 0 && ms < pictures_to {
            let mut f = frame();
            (f.audio, f.frame_rate, f.timestamp) = (Vec::new(), (25, 1), of_pictures);
            g.take_sound(&mut st, &f, true, now);
            st.aenc.as_ref()?;
        }
        let at = base + (ms + stamp) * 10_000;
        let first = start + (ms + number) * 48;
        let f = TappedFrame::sound(vec![vec![0.25f32; 480]; 2], 48_000, (25, 1), at, at)
            .with_account(Some(Account::taken(first, 48_000, Clock::Site(7))));
        let Some(t0) = g.take_sound(&mut st, &f, true, now) else {
            continue;
        };
        let next = st.aenc.as_ref()?.next_in()?;
        if let Some(before) = before {
            assert!(next > before, "at {ms} ms: nothing written");
            missing += (next - before - 480) / 48;
        }
        before = Some(next);
        // (With the pictures gone, by the origin the next one would be placed by.)
        let pictures = if ms < pictures_to { of_pictures } else { at };
        assert_eq!(
            (next - 480) * 10_000_000,
            (pictures - t0) * 48_000,
            "at {ms} ms"
        );
    }
    Some(Taken {
        missing,
        end: before? / 48,
        left_out: g.sound_left_out.load(Ordering::Relaxed),
        moved: g.sound_moved.load(Ordering::Relaxed),
    })
}

/// One block numbered ten minutes ahead, or behind, ten seconds into a minute: that block is
/// silence, and all the others are there; with pictures and once they stopped, and where its
/// stamp is as wrong too.
#[test]
fn one_wrong_number_costs_a_recording_one_block() {
    for number in [600_000, -600_000] {
        for pictures_to in [60_000, 5_000] {
            for stamp in [0, number] {
                let wrong = Wrong {
                    from: 10_000,
                    to: 10_010,
                    number,
                    stamp,
                };
                let Some(got) = record(60, pictures_to, wrong, false) else {
                    idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
                    return;
                };
                assert_eq!((got.missing, got.end), (10, 60_000), "{number}, {stamp}");
                assert_eq!((got.left_out, got.moved), (1, 0));
            }
        }
    }
}

/// Numbers that go elsewhere and stay there, back or ahead: silence for the moment it takes to
/// believe them, then every block; and the same when they come right again. The stamps stay
/// right.
#[test]
fn numbers_that_stay_elsewhere_are_followed_in_a_moment() {
    for number in [-2_000, 2_000, 600_000] {
        for pictures_to in [30_000, 5_000] {
            let wrong = Wrong {
                from: 10_000,
                to: 20_000,
                number,
                stamp: 0,
            };
            let Some(got) = record(30, pictures_to, wrong, false) else {
                idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
                return;
            };
            assert_eq!((got.missing, got.end), (2 * 240, 30_000), "{number}");
            assert_eq!((got.left_out, got.moved), (2 * 24, 2), "{number}");
        }
    }
}

/// The source's whole clock is set back by 2 s, numbers and stamps: with pictures, which are
/// set back too, and without, the sound goes on after the moment it takes to believe it, and
/// the output's time is as long as what was recorded.
#[test]
fn a_clock_set_back_costs_the_sound_a_moment() {
    for pictures_to in [30_000, 5_000] {
        let wrong = Wrong {
            from: 10_000,
            to: 30_000,
            number: -2_000,
            stamp: -2_000,
        };
        let Some(got) = record(30, pictures_to, wrong, true) else {
            idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
            return;
        };
        assert_eq!((got.missing, got.end), (240, 30_000), "{pictures_to}");
        assert_eq!((got.left_out, got.moved), (24, 1));
    }
}

/// Sound left out for its number doesn't keep the silence away that stands in for sound that
/// doesn't come: no block of it counts as heard, and a second on, the pictures bring silence.
#[test]
fn silence_stands_in_for_sound_that_is_left_out() {
    use idn_sound::time::{Account, Clock};
    let g = testing::group(Vec::new());
    let mut st = EncodeState::new(1);
    let base = 1_600_000_000 * 10_000_000i64;
    let start = super::numbered::number_at(base, 48_000);
    let zero = Instant::now();
    let mut f = frame();
    (f.audio, f.timestamp) = (Vec::new(), base);
    g.take_sound(&mut st, &f, true, zero);
    if st.aenc.is_none() {
        idn_common::testing::skip("ffmpeg", "no AAC encoder in this FFmpeg");
        return;
    }
    let block = |st: &mut EncodeState, ms: i64, off: i64| {
        let at = base + ms * 10_000;
        let first = start + ms * 48 + off;
        let f = TappedFrame::sound(vec![vec![0.25f32; 480]; 2], 48_000, (30, 1), at, at)
            .with_account(Some(Account::taken(first, 48_000, Clock::Site(7))));
        let now = zero + Duration::from_millis(ms as u64);
        g.take_sound(st, &f, true, now).is_some()
    };
    assert!(block(&mut st, 0, 0));
    // As if that had been two seconds ago; then numbers that are elsewhere at every block.
    let Some(long_ago) = Instant::now().checked_sub(Duration::from_secs(2)) else {
        return; // (The machine has only just started.)
    };
    st.last_audio = Some(long_ago);
    for k in 1..=200 {
        assert!(!block(&mut st, 10 * k, (k % 7 + 1) * 480_000));
        if k % 4 == 0 {
            f.timestamp = base + 10 * k * 10_000;
            let now = zero + Duration::from_millis(10 * k as u64);
            g.take_sound(&mut st, &f, true, now);
        }
    }
    assert_eq!(st.last_audio, Some(long_ago));
    assert_eq!(g.sound_left_out.load(Ordering::Relaxed), 200);
    let next = st.aenc.as_ref().and_then(|a| a.next_in()).expect("begun");
    assert!(next >= 2_000 * 48, "silence up to the picture: {next}");
}

/// A picture dropped from the queue keeps its sound's number, shared with another group or
/// not.
#[test]
fn a_dropped_picture_keeps_its_sounds_number() {
    let account = numbered_block(5).account;
    let mut only = Arc::new(Picture::from(frame().with_account(account)));
    let other = only.clone();
    let mut mine = other.clone();
    drop_picture_keep_sound(&mut mine);
    assert_eq!(mine.account, account);
    drop((mine, other));
    drop_picture_keep_sound(&mut only);
    assert!(only.planes.is_empty());
    assert_eq!(only.account, account);
}

/// An encoder that looks two pictures ahead: they come out at its end.
struct Ahead(Vec<Encoded>);

impl VideoEncoder for Ahead {
    fn encode(
        &mut self,
        _planes: &[Plane],
        _layout: Fourcc,
        pts: i64,
        force_keyframe: bool,
    ) -> std::io::Result<Vec<Encoded>> {
        self.0.push(Encoded {
            data: vec![1],
            keyframe: force_keyframe,
            extra: Vec::new(),
            pts: Some(pts),
        });
        Ok(if self.0.len() > 2 {
            vec![self.0.remove(0)]
        } else {
            Vec::new()
        })
    }

    fn finish(&mut self) -> std::io::Result<Vec<Encoded>> {
        Ok(std::mem::take(&mut self.0))
    }
}

/// Notes the GPU each picture is given with.
#[cfg(feature = "gpu")]
struct OnWhich(Arc<std::sync::Mutex<Vec<Option<u64>>>>);

#[cfg(feature = "gpu")]
impl VideoEncoder for OnWhich {
    fn encode(
        &mut self,
        _planes: &[Plane],
        _layout: Fourcc,
        _pts: i64,
        _force_keyframe: bool,
    ) -> std::io::Result<Vec<Encoded>> {
        panic!("from memory: it has no samples there");
    }

    fn encode_gpu(
        &mut self,
        _picture: &idn_open_protocol::gpu::GpuPicture,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        _pts: i64,
        _force_keyframe: bool,
    ) -> Option<std::io::Result<Vec<Encoded>>> {
        let on = idn_open_protocol::gpu::device_key(&hand.device);
        self.0.lock().unwrap().push(on);
        Some(Ok(Vec::new()))
    }
}

/// A picture that waits for its encoder while the application gives the output another GPU, or
/// none, is encoded on the one it is on; one that doesn't say which is passed over.
#[cfg(feature = "gpu")]
#[test]
fn a_waiting_picture_is_encoded_on_its_own_gpu() {
    use idn_open_protocol::api::{Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig};
    use idn_open_protocol::gpu::{GpuHandIn, device_key, open_device, slot_layout};
    use idn_open_protocol::picture::{Depth, sizes_only};
    let open = || open_device("test", false);
    let (Some(first), Some(second)) = (open(), open()) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let out = Output::new(&publisher, OutputConfig::new("Waiting")).unwrap();
    let waiting: Arc<std::sync::Mutex<Vec<TappedFrame>>> = Arc::default();
    let queue = waiting.clone();
    let _tap = out.tap_gpu_precise_while(
        || true,
        move |f: &TappedFrame| queue.lock().unwrap().push(f.clone()),
    );
    let send = |hand: &GpuHandIn| {
        let (planes, bytes) = slot_layout(&[(64, 32), (32, 32), (32, 32)], Depth::Eight);
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let f = PlanarFrame {
            layout: Fourcc::Shq2,
            width: 64,
            height: 32,
            planes: Arc::new(sizes_only(&[(64, 32), (32, 32), (32, 32)])),
            ..Default::default()
        };
        out.send_planes_gpu_sizes(f, &buffer, &planes).unwrap();
    };
    for hand in [&first, &second] {
        out.use_gpu(Some(hand.clone()));
        send(hand);
    }
    out.use_gpu(None);
    let mut waiting = std::mem::take(&mut *waiting.lock().unwrap());
    assert_eq!(waiting.len(), 2);
    let mut unsaid = waiting[0].clone();
    unsaid.gpu_hand = None;
    waiting.push(unsaid);

    let g = testing::group(Vec::new());
    let mut st = EncodeState::new(1);
    st.enc.opened(false, false);
    let given = Arc::new(std::sync::Mutex::new(Vec::new()));
    st.venc = Some((Box::new(OnWhich(given.clone())), (64, 32), 6_000_000));
    for f in waiting {
        g.encode_picture(&mut st, &f.into(), (64, 32), 0, true);
    }
    let keys = [&first, &second].map(|h| device_key(&h.device));
    assert_eq!(*given.lock().unwrap(), keys);
    assert!(st.venc.is_some());
}

/// A recording with an encoder of its own, stopped: it ends once the pictures the encoder
/// held are in its queue, before its group does; stopped after the group ended, at once.
#[test]
fn a_stopped_recording_gets_the_pictures_its_encoder_holds() {
    let settings = StreamSettings::default();
    let d = testing::recording("/nowhere/a.mp4".into(), &settings);
    let mut g = testing::group(vec![d.clone()]);
    Arc::get_mut(&mut g).expect("nobody else has it").at_leisure = true;
    let mut st = EncodeState::new(1);
    st.enc.opened(false, true);
    st.venc = Some((Box::new(Ahead(Vec::new())), (4, 2), 6_000_000));
    for i in 0..5 {
        let mut f = frame();
        f.timestamp = i * 400_000;
        g.encode_picture(&mut st, &f.into(), (4, 2), 0, true);
    }
    let times = || -> Vec<i64> {
        let mut q = d.queue.lock().unwrap();
        std::iter::from_fn(|| q.pop().map(|w| w.pkt.pts)).collect()
    };
    assert_eq!(times(), [0, 3_600, 7_200]);
    assert!(!g.give_held(&mut st), "nobody stopped");

    let stopped = std::sync::Mutex::default();
    g.dests.lock().unwrap().clear();
    g.stop_last(&d, &stopped);
    assert_eq!(stopped.lock().unwrap().len(), 1);
    assert!(!d.stop.load(Ordering::Relaxed), "waits for them");
    assert!(g.give_held(&mut st));
    g.end();
    assert!(d.stop.load(Ordering::Relaxed) && g.stop.load(Ordering::Relaxed));
    assert_eq!(times(), [10_800, 14_400]);

    let late = testing::recording("/nowhere/b.mp4".into(), &settings);
    g.stop_last(&late, &stopped);
    assert!(late.stop.load(Ordering::Relaxed));
}
