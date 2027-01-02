use super::*;
use crate::frame::Ycc;
use crate::mixing::Trial;
use idn_open_protocol::color::linear;
use idn_open_protocol::gpu::ReadBuffers;

/// A GPU mixing in linear light, or none: the test then skips.
fn gpu(w: usize, h: usize) -> Option<Gpu> {
    match Gpu::new(w, h) {
        Ok(mut g) => {
            g.mixing = Mixing::Linear;
            Some(g)
        }
        Err(e) => {
            idn_common::testing::skip("gpu", e);
            None
        }
    }
}

fn grey(w: usize, h: usize, y: u8) -> Arc<Frame> {
    Arc::new(Frame::solid(w, h, Ycc(y, 128, 128)))
}

/// Any samples, far from the program's gamut too.
fn wild(w: usize, h: usize) -> Frame {
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    let [y, cb, cr] = f.planes_mut();
    for (i, v) in y.iter_mut().enumerate() {
        *v = (16 + (i % w * 7 + i / w * 13) % 220) as u8;
    }
    for i in 0..cb.len() {
        cb[i] = (16 + (i % cw * 11 + i / cw * 5) % 225) as u8;
        cr[i] = (16 + (i % cw * 3 + i / cw * 19) % 225) as u8;
    }
    f
}

/// Muted colours, neither dark nor bright: every channel well above no light, where the exact
/// sums and a half float are close.
fn muted(w: usize, h: usize, seed: usize) -> Frame {
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    let [y, cb, cr] = f.planes_mut();
    for (i, v) in y.iter_mut().enumerate() {
        *v = (80 + (i % w * 7 + i / w * 3 + seed * 31) % 110) as u8;
    }
    for i in 0..cb.len() {
        cb[i] = (120 + (i % cw + i / cw + seed) % 17) as u8;
        cr[i] = (120 + (i % cw * 2 + i / cw + seed) % 17) as u8;
    }
    f
}

fn on_bus(p: &Arc<Frame>, w: usize, h: usize) -> Layer {
    Layer::fitted(p.clone(), w, h)
}

fn alone(p: &Arc<Frame>, w: usize, h: usize) -> Scene {
    Scene {
        width: w,
        height: h,
        program: on_bus(p, w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    }
}

fn between(a: &Arc<Frame>, b: &Arc<Frame>, kind: Kind, t: f32, (w, h): (usize, usize)) -> Scene {
    Scene {
        transition: Some((on_bus(b, w, h), kind, t)),
        ..alone(a, w, h)
    }
}

/// All of `f` is this grey.
fn is_grey(f: &Frame, y: u8, what: &str) {
    let off = |plane: &[u8], v: u8| plane.iter().find(|s| **s != v).copied();
    assert_eq!(off(f.y(), y), None, "{what}: luma of {y}");
    assert_eq!(off(f.cb(), 128), None, "{what}: Cb");
    assert_eq!(off(f.cr(), 128), None, "{what}: Cr");
}

/// The most any two samples differ.
fn apart(a: &Frame, b: &Frame) -> u8 {
    assert_eq!(
        (a.width, a.height, a.sampling),
        (b.width, b.height, b.sampling)
    );
    [(a.y(), b.y()), (a.cb(), b.cb()), (a.cr(), b.cr())]
        .into_iter()
        .flat_map(|(p, q)| p.iter().zip(q).map(|(x, y)| x.abs_diff(*y)))
        .max()
        .unwrap_or(0)
}

fn words(f: &Frame) -> Vec<Vec<u16>> {
    [f.y(), f.cb(), f.cr()]
        .map(|p| p.iter().map(|v| u16::from(*v) << 8).collect())
        .to_vec()
}

const LUMA: Kind = Kind::Luma {
    pattern: 0,
    soft: 0.2,
    invert: false,
};

/// One already there stays where it is, a new one takes a place that isn't needed, and the same
/// one twice is made once.
#[test]
fn what_is_held_stays_in_its_place() {
    let none = [None; LAYERS];
    let want = [Some(1), Some(2), None];
    assert_eq!(places(none, want), [Some((0, true)), Some((1, true)), None]);
    let held = [Some(1), Some(2), None];
    // Swapped: nothing is made.
    assert_eq!(
        places(held, [Some(2), Some(1), None]),
        [Some((1, false)), Some((0, false)), None]
    );
    // A new program beside a still preview.
    assert_eq!(
        places(held, [Some(3), Some(2), None]),
        [Some((0, true)), Some((1, false)), None]
    );
    assert_eq!(
        places(none, [Some(7), Some(7), Some(8)]),
        [Some((0, true)), Some((0, false)), Some((1, true))]
    );
    assert_eq!(
        places([Some(1), Some(2), Some(3)], [Some(4), Some(5), Some(3)]),
        [Some((0, true)), Some((1, true)), Some((2, false))]
    );
}

/// Each layer is made light as it is shown: chroma interpolated only where it is scaled, alpha
/// only where it is keyed, a pattern as levels; a preview only while it shows.
#[test]
fn pictures_are_made_light_as_they_are_shown() {
    let (w, h) = (64, 36);
    let (a, small) = (grey(w, h, 50), grey(32, 18, 60));
    let mut keyed = Frame::black(w, h);
    keyed.a = Some(vec![9; w * h]);
    let keyed = Arc::new(keyed);
    let how = |s: &Scene| wanted(s).map(|w| w.map(|w| w.how));
    let bus = How {
        smooth: false,
        alpha: false,
        levels: false,
    };
    let scaled = How {
        smooth: true,
        ..bus
    };
    let over = How { alpha: true, ..bus };
    let size = (w, h);
    assert_eq!(
        how(&between(&a, &small, Kind::Mix, 0.5, size)),
        [Some(bus), Some(scaled), None]
    );
    for (kind, t) in [(Kind::Mix, 0.0), (Kind::Cut, 0.5), (Kind::Stinger(1), 0.5)] {
        let got = how(&between(&a, &small, kind, t, size));
        assert_eq!(got, [Some(bus), None, None], "{kind:?}");
    }
    // Alpha counts in a zoom and a stinger's clip, not on a bus.
    let zoom = How {
        smooth: true,
        ..over
    };
    for (kind, t, want) in [
        (Kind::Zoom, 0.5, zoom),
        (Kind::Zoom, 1.0, bus),
        (Kind::Mix, 0.5, bus),
    ] {
        let got = how(&between(&keyed, &keyed, kind, t, size));
        assert_eq!(got, [Some(bus), Some(want), None], "{kind:?}");
    }
    let mut s = alone(&a, w, h);
    s.stinger = Some(on_bus(&keyed, w, h));
    assert_eq!(how(&s), [Some(bus), None, Some(over)]);
    let mut s = between(&a, &a, LUMA, 0.5, size);
    s.pattern = Some(on_bus(&small, w, h));
    let levels = How {
        levels: true,
        ..bus
    };
    assert_eq!(how(&s), [Some(bus), Some(bus), Some(levels)]);
}

/// Only a picture at its own size with nothing over it goes the coded way.
#[test]
fn a_picture_alone_is_plain() {
    let (w, h) = (64, 36);
    let (a, small) = (grey(w, h, 50), grey(32, 18, 60));
    let size = (w, h);
    assert!(plain(&alone(&a, w, h)));
    assert!(plain(&between(&a, &small, Kind::Mix, 0.0, size)));
    assert!(plain(&between(&a, &small, Kind::Stinger(1), 0.5, size)));
    assert!(!plain(&between(&a, &a, Kind::Mix, 0.1, size)));
    assert!(!plain(&alone(&small, w, h)), "scaled");
    let mut s = alone(&a, w, h);
    s.ftb = 0.1;
    assert!(!plain(&s));
    let mut s = alone(&a, w, h);
    s.stinger = Some(on_bus(&a, w, h));
    assert!(!plain(&s));
    // In another transfer.
    let mut hdr = Frame::black(w, h);
    hdr.color = hdr_colours(Transfer::Pq);
    assert!(!plain(&alone(&Arc::new(hdr), w, h)));
    // With more than its 8 bits.
    let deep = with_original((*a).clone(), ColorConfig::default(), 402 << 6);
    assert!(!plain(&alone(&deep, w, h)));
}

/// `f` that came from a grey of 16 bits, `y`, in the colours `color`.
fn with_original(mut f: Frame, color: ColorConfig, y: u16) -> Arc<Frame> {
    let (w, h) = (f.width, f.height);
    let c = vec![128 << 8; Frame::chroma_width(w) * h];
    f.original = Some(Arc::new(Original {
        color,
        samples: Samples::Here([vec![y; w * h], c.clone(), c]),
    }));
    Arc::new(f)
}

/// A picture that came with more than its 8 bits is composed from what came, alone at its own
/// size too: a level between two of 8 bits is both, half and half; an HDR one's white is the SDR
/// white, or below it by the shoulder that is set, which the next frame takes. The coded way
/// takes its 8 bits.
#[test]
fn an_original_is_composed_from_all_its_bits() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(mut g) = gpu(w, h) else { return };
    let own = Frame::solid(w, h, Ycc(70, 128, 128));
    let s = alone(
        &with_original(own.clone(), ColorConfig::default(), 402 << 6),
        w,
        h,
    );
    let f = g.compose(&s).unwrap();
    assert!(f.y().iter().all(|v| *v == 100 || *v == 101));
    let sum: u64 = f.y().iter().map(|v| u64::from(*v)).sum();
    let mean = sum as f64 / (w * h) as f64;
    assert!((mean - 100.5).abs() < 0.05, "{mean}");
    g.mixing = Mixing::Coded;
    is_grey(&g.compose(&s).unwrap(), 70, "coded");
    g.mixing = Mixing::Linear;
    let white = with_original(own, hdr_colours(Transfer::Pq), 573 << 6);
    let s = alone(&white, w, h);
    let f = g.compose(&s).unwrap();
    assert!(f.y().iter().all(|v| v.abs_diff(235) <= 1), "{}", f.y()[0]);
    g.shoulder = Shoulder {
        knee: 0.5,
        ..Shoulder::default()
    };
    let bent = g.compose(&s).unwrap();
    assert!(bent.y().iter().all(|v| *v < 230), "{}", bent.y()[0]);
}

/// An HDR program that is only taken on the GPU is never read back, in 8 bits or 16, mixed in
/// linear light or on its coded samples; it is the picture that is read back otherwise, and each
/// frame's stays its own while it is held. On the coded samples it is a picture there only while
/// something takes it there, and is read back while nothing does.
#[test]
fn an_hdr_program_taken_on_the_gpu_stays_there() {
    let _one = crate::GPU_TESTS.lock_ok();
    // (A chroma width that is odd, and an odd height.)
    let (w, h) = (322, 91);
    let Some(mut g) = gpu(w, h) else { return };
    let (a, b) = (Arc::new(wild(w, h)), Arc::new(muted(w, h, 1)));
    let s = between(&a, &b, Kind::Mix, 0.4, (w, h));
    g.set_hdr(Transfer::Pq);
    g.gpu_only = true;
    for (mixing, is_420) in [
        (Mixing::Linear, false),
        (Mixing::Linear, true),
        (Mixing::Coded, false),
        (Mixing::Coded, true),
    ] {
        (g.mixing, g.hdr_420) = (mixing, is_420);
        (g.hdr_gpu_only, g.hdr_on_gpu) = (false, false);
        let before = g.read_backs();
        g.compose(&s).unwrap();
        let here = g.take_hdr_program().expect("the HDR program");
        assert_eq!((here.is_420, g.read_backs()), (is_420, before + 1));
        assert_eq!(here.picture.is_some(), mixing == Mixing::Linear);
        let here = here.samples.expect("read back");
        // Nothing takes it: one that isn't a picture there is read all the same.
        g.hdr_gpu_only = true;
        g.compose(&s).unwrap();
        let idle = g.take_hdr_program().expect("the HDR program");
        assert!(idle.samples.is_some() != idle.picture.is_some());
        g.hdr_on_gpu = true;
        let before = g.read_backs();
        let held: Vec<GpuPicture> = (0..3)
            .map(|_| {
                g.compose(&s).unwrap();
                let there = g.take_hdr_program().expect("the HDR program");
                assert!(there.samples.is_none());
                there.picture.expect("on the GPU")
            })
            .collect();
        assert_eq!(g.read_backs(), before, "nothing read back");
        for (k, p) in held.iter().enumerate() {
            assert_eq!(p.desc.color.transfer, Transfer::Pq);
            let others = &held[k + 1..];
            assert!(others.iter().all(|o| !Arc::ptr_eq(&o.buffer, &p.buffer)));
            let planes = p
                .read_planes16_kept(&g.hand_in(), &ReadBuffers::default())
                .expect("read");
            let chroma = planes[1].iter().zip(&planes[2]).flat_map(|(b, r)| [*b, *r]);
            let packed: Vec<u16> = planes[0].iter().copied().chain(chroma).collect();
            assert!(packed == here, "{mixing:?}, 4:2:0 {is_420}");
        }
        // Taken both ways: both, the same.
        g.hdr_gpu_only = false;
        g.compose(&s).unwrap();
        let both = g.take_hdr_program().expect("the HDR program");
        assert!(both.picture.is_some() && both.samples == Some(here));
    }
}

/// An HDR program mixed on its coded samples: nothing of it is read back while nothing takes
/// it; taken, its 16-bit picture is, and its 8-bit one stays on the GPU, where the multiview has
/// its tile of it.
#[test]
fn a_coded_hdr_program_is_read_back_only_as_far_as_it_is_taken() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (322, 91);
    let Some(mut g) = gpu(w, h) else { return };
    let (a, b) = (Arc::new(wild(w, h)), Arc::new(muted(w, h, 1)));
    let s = between(&a, &b, Kind::Mix, 0.4, (w, h));
    g.mixing = Mixing::Coded;
    g.set_hdr(Transfer::Pq);
    (g.hdr_skips_8bit, g.share_program) = (true, true);
    assert!(g.small_without_samples());
    g.hdr_unwanted = true;
    let before = g.read_backs();
    let out = g.compose(&s).unwrap();
    assert!(out.y().is_empty());
    let none = g.take_hdr_program().expect("its 16-bit pass ran");
    assert!(none.samples.is_none() && none.picture.is_none());
    assert_eq!(g.read_backs(), before, "nothing takes it");
    assert!(
        g.program_small_on_gpu(64, 36).is_some(),
        "the multiview's tile"
    );
    // Taken from now on: the next frame has its samples.
    g.hdr_unwanted = false;
    let out = g.compose(&s).unwrap();
    assert!(out.y().is_empty());
    let taken = g.take_hdr_program().expect("the HDR program");
    assert!(taken.samples.is_some_and(|d| d.iter().any(|v| *v != 0)));
    assert_eq!(g.read_backs(), before + 1, "its 16 bits alone");
}

/// A trial tells how long a dissolve takes, or only that it works; reads nothing back; and
/// leaves its passes to the compositor it was made for.
#[test]
fn a_trial_measures_and_leaves_its_passes() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(g) = gpu(w, h) else { return };
    let seed = g.seed();
    let frame = Duration::from_millis(16);
    for transfer in [Transfer::Sdr, Transfer::Pq] {
        let mut t = Gpu::from_seed(&seed, w, h);
        t.set_hdr(transfer);
        match t.try_linear((w, h), frame, 3) {
            Trial::Took { ms, frame_ms } => assert!(ms > 0.0 && frame_ms == 16.0, "{ms}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(t.read_backs(), 0);
        let mut program = Gpu::from_seed(&seed, w, h);
        program.give_mix(t.into_mix().expect("its passes"));
        assert!(program.linear.is_some());
        program.mixing = Mixing::Linear;
        let half = between(&grey(w, h, 16), &grey(w, h, 235), Kind::Mix, 0.5, (w, h));
        is_grey(&program.compose(&half).unwrap(), 180, "with those passes");
    }
    let mut t = Gpu::from_seed(&seed, w, h);
    assert_eq!(t.try_linear((w, h), frame, 0), Trial::Works);
    let most = g.device.limits().max_texture_dimension_2d;
    let wide = (most as usize + 2, 2);
    assert_eq!(t.try_linear(wide, frame, 3), Trial::TooSmall(most));
}

/// Half of white and black is half the light: 180 in 8 bits, where the samples' half is 126; by
/// a dissolve, a fade and the fade to black. In a PQ program 510 of 1023, and its SDR copy is
/// the SDR program.
#[test]
fn half_of_white_and_black_is_half_the_light() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (322, 91);
    let Some(mut g) = gpu(w, h) else { return };
    let (black, white) = (grey(w, h, 16), grey(w, h, 235));
    let half = between(&black, &white, Kind::Mix, 0.5, (w, h));
    let mut faded = alone(&white, w, h);
    faded.ftb = 0.5;
    let fade = between(&white, &black, Kind::Fade, 0.25, (w, h));
    for out in [OutChroma::S422, OutChroma::S420, OutChroma::S420As422] {
        g.out_chroma = out;
        for (s, what) in [(&half, "dissolve"), (&faded, "to black"), (&fade, "fade")] {
            let f = g.compose(s).unwrap();
            assert_eq!(f.sampling, out.sampling());
            is_grey(&f, 180, what);
        }
    }
    g.mixing = Mixing::Coded;
    g.out_chroma = OutChroma::S422;
    is_grey(&g.compose(&half).unwrap(), 126, "coded");
    g.mixing = Mixing::Linear;
    g.set_hdr(Transfer::Pq);
    is_grey(&g.compose(&half).unwrap(), 180, "the SDR copy");
    let (p216, is_420) = g.take_hdr().expect("the HDR program");
    assert!(!is_420);
    assert_eq!(p216.len(), 2 * w * h);
    assert!(p216[..w * h].iter().all(|v| (v + 32) >> 6 == 510));
    assert!(p216[w * h..].iter().all(|v| (v + 32) >> 6 == 512));
}

/// Nothing moves when a transition starts or ends: between two alike pictures, of any colours,
/// every one of them is that picture to the bit; and a picture alone is what the coded way makes.
#[test]
fn a_dissolve_between_alike_pictures_changes_nothing() {
    let _one = crate::GPU_TESTS.lock_ok();
    for (w, h) in [(640, 360), (322, 91)] {
        let Some(mut g) = gpu(w, h) else { return };
        let (a, b) = (Arc::new(wild(w, h)), Arc::new(wild(w, h)));
        // Its chroma rows in pairs: what a 4:2:0 program can show as it is.
        let paired = Arc::new(wild(w, h).into_420().into_422());
        for kind in [Kind::Mix, Kind::Wipe(Direction::Circle, 0.2), LUMA] {
            for t in [0.01, 0.5, 1.0] {
                let mut s = between(&a, &b, kind, t, (w, h));
                s.pattern = Some(on_bus(&b, w, h));
                g.out_chroma = OutChroma::S422;
                let got = g.compose(&s).unwrap();
                assert_eq!(apart(&got, &a), 0, "{w}x{h} {kind:?} at {t}");
                let s = between(&paired, &paired, Kind::Mix, t, (w, h));
                g.out_chroma = OutChroma::S420;
                let got = g.compose(&s).unwrap();
                let want = (*paired).clone().into_420();
                assert_eq!(apart(&got, &want), 0, "{w}x{h} 4:2:0 at {t}");
            }
        }
        for out in [OutChroma::S422, OutChroma::S420, OutChroma::S420As422] {
            g.out_chroma = out;
            let linear = g.compose(&alone(&a, w, h)).unwrap();
            g.mixing = Mixing::Coded;
            let coded = g.compose(&alone(&a, w, h)).unwrap();
            g.mixing = Mixing::Linear;
            assert_eq!(linear, coded, "{out:?}");
        }
    }
}

/// Transitions between two pictures are what the exact sums make of them, in 8 bits and as the
/// 16-bit PQ and HLG program, 4:2:2 and 4:2:0.
#[test]
fn mixes_are_what_the_exact_sums_make() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (322, 91);
    let Some(mut g) = gpu(w, h) else { return };
    let (a, b) = (Arc::new(muted(w, h, 1)), Arc::new(muted(w, h, 2)));
    let mut ramp = Frame::black(w, h);
    for (i, v) in ramp.y_mut().iter_mut().enumerate() {
        *v = (16 + i % w * 219 / (w - 1)) as u8;
    }
    let ramp = Arc::new(ramp);
    let soft = |s: f64, t: f64, soft: f64| ((t * (1.0 + soft) - s) / soft).clamp(0.0, 1.0);
    let across = |x: usize| (x as f64 + 0.5) / w as f64;
    let level = |x: usize| (i32::from(ramp.y()[x]) - 16) as f64 / 219.0;
    type Weight<'a> = &'a dyn Fn(usize) -> f64;
    let wipe = Kind::Wipe(Direction::Left, 0.1);
    let kinds: [(Kind, Weight<'_>); 3] = [
        (Kind::Mix, &|_| 0.3),
        (wipe, &|x| soft(across(x), 0.3, f64::from(0.1f32))),
        (LUMA, &|x| soft(level(x), 0.3, f64::from(0.2f32))),
    ];
    let desc = PictureDesc::eight(Fourcc::Shq2, w as u32, h as u32);
    let cut = Shoulder::default();
    for transfer in [Transfer::Sdr, Transfer::Pq, Transfer::Hlg] {
        g.set_hdr(transfer);
        let space = Space::of(&match transfer {
            Transfer::Sdr => ColorConfig::default(),
            t => hdr_colours(t),
        });
        let light = |f: &Frame| linear::picture_in(&desc, &words(f), space, cut, false);
        let (la, lb) = (light(&a), light(&b));
        for (kind, weight) in kinds {
            let mut s = between(&a, &b, kind, 0.3, (w, h));
            s.pattern = Some(on_bus(&ramp, w, h));
            let mix: Vec<[f64; 4]> = la
                .iter()
                .zip(&lb)
                .enumerate()
                .map(|(i, (p, q))| {
                    let k = weight(i % w);
                    std::array::from_fn(|c| p[c] + (q[c] - p[c]) * k)
                })
                .collect();
            for is_420 in [false, true] {
                (g.hdr_420, g.out_chroma) = match is_420 {
                    true => (true, OutChroma::S420),
                    false => (false, OutChroma::S422),
                };
                let got = g.compose(&s).unwrap();
                // (An HDR program's 8-bit picture is always 4:2:2.)
                let desc = PictureDesc::eight(got.sampling.fourcc(), w as u32, h as u32);
                let want = linear::picture_out(&desc, &mix, space, cut);
                for (g, w) in words(&got).iter().flatten().zip(want.iter().flatten()) {
                    assert!(g.abs_diff(*w) <= 256, "{transfer:?} {kind:?}: {g} for {w}");
                }
                if transfer == Transfer::Sdr {
                    continue;
                }
                let (sixteen, was_420) = g.take_hdr().expect("the HDR program");
                assert_eq!(was_420, is_420);
                let layout = if is_420 { Fourcc::Shq0 } else { Fourcc::Shq2 };
                let desc = PictureDesc::sixteen(layout, w as u32, h as u32, 16)
                    .with_color(hdr_colours(transfer));
                let want = linear::picture_out(&desc, &mix, space, cut);
                let mut packed = want[0].clone();
                packed.extend(want[1].iter().zip(&want[2]).flat_map(|(b, r)| [*b, *r]));
                assert_eq!(sixteen.len(), packed.len());
                // (Within a 10-bit step.)
                for (g, w) in sixteen.iter().zip(&packed) {
                    assert!(g.abs_diff(*w) <= 64, "{transfer:?} {kind:?}: {g} for {w}");
                }
            }
        }
    }
}

/// Lines of black and white a pixel wide, shown at half size, are the grey of half their light.
#[test]
fn fine_lines_made_smaller_keep_their_light() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(mut g) = gpu(w, h) else { return };
    let mut lines = Frame::black(2 * w, 2 * h);
    for (i, v) in lines.y_mut().iter_mut().enumerate() {
        *v = [16, 235][i % 2];
    }
    let s = alone(&Arc::new(lines), w, h);
    is_grey(&g.compose(&s).unwrap(), 180, "at half size");
    // Averaged, below half size.
    let mut lines = Frame::black(4 * w, 4 * h);
    for (i, v) in lines.y_mut().iter_mut().enumerate() {
        *v = [16, 235][i % 2];
    }
    let s = alone(&Arc::new(lines), w, h);
    is_grey(&g.compose(&s).unwrap(), 180, "at a quarter");
}

/// A white clip whose edge is transparent, scaled up over white, is white all over: what lies
/// under the transparent part doesn't show at the edge (it does on the samples).
#[test]
fn a_scaled_edge_has_no_dark_fringe() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(mut g) = gpu(w, h) else { return };
    let (sw, sh) = (w / 2, h / 2);
    let mut clip = Frame::black(sw, sh);
    let there = |i: usize| i % sw < sw / 2;
    for (i, v) in clip.y_mut().iter_mut().enumerate() {
        *v = if there(i) { 235 } else { 16 };
    }
    clip.a = Some((0..sw * sh).map(|i| 255 * u8::from(there(i))).collect());
    let mut s = alone(&grey(w, h, 235), w, h);
    s.stinger = Some(on_bus(&Arc::new(clip), w, h));
    is_grey(&g.compose(&s).unwrap(), 235, "linear");
    g.mixing = Mixing::Coded;
    let coded = g.compose(&s).unwrap();
    assert!(coded.y().iter().any(|v| *v < 220), "the samples' way");
}

/// A zoom brings the preview's bars with it, black, or clear for a preview with alpha; around it
/// is the program.
#[test]
fn a_zoom_brings_its_bars() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let white = grey(w, h, 235);
    let opaque = Frame::solid(480, 360, Ycc(100, 128, 128));
    let mut keyed = opaque.clone();
    keyed.a = Some(vec![255; 480 * 360]);
    for (preview, bar) in [(opaque, 16), (keyed, 235)] {
        let s = between(&white, &Arc::new(preview), Kind::Zoom, 0.5, (w, h));
        let f = g.compose(&s).unwrap();
        // Half size, centred: from 160 to 480, the picture itself from 200 to 440.
        let row = &f.y()[180 * w..181 * w];
        for (x, y) in [
            (100, 235),
            (170, bar),
            (210, 100),
            (320, 100),
            (430, 100),
            (470, bar),
            (500, 235),
        ] {
            assert_eq!(row[x], y, "at {x}");
        }
        assert_eq!(f.y()[50 * w + 320], 235, "above it");
    }
}

/// A picture of 16 bits on this GPU is mixed from where it lies, with all its bits: a level
/// between two of 8 bits comes out as both, half and half.
#[test]
fn a_deeper_picture_on_the_gpu_keeps_its_bits() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(mut g) = gpu(w, h) else { return };
    let hand = g.hand_in();
    let desc = PictureDesc::sixteen(Fourcc::Shq0, w as u32, h as u32, 10);
    let (planes, bytes) = slot_layout(&desc.plane_sizes(), desc.depth);
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test"),
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    // Luma 100.5, no colour.
    let mut data = vec![0u8; bytes as usize];
    for (k, at) in data.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let luma = (k as u64 * 2) < planes[1].offset;
        let v: u16 = if luma { 402 << 6 } else { 128 << 8 };
        *at = v.to_le_bytes();
    }
    hand.queue.write_buffer(&buffer, 0, &data);
    let picture = GpuPicture::new(Arc::new(buffer), planes, desc);
    let p = Arc::new(Frame::on_gpu(picture, hand, Arc::default()));
    let f = g.compose(&between(&p, &p, Kind::Mix, 0.5, (w, h))).unwrap();
    assert!(f.y().iter().all(|v| *v == 100 || *v == 101));
    let sum: u64 = f.y().iter().map(|v| u64::from(*v)).sum();
    let mean = sum as f64 / (w * h) as f64;
    assert!((mean - 100.5).abs() < 0.05, "{mean}");
    assert!(f.cb().iter().chain(f.cr()).all(|v| *v == 128));
    assert!(
        g.held.iter().flatten().all(Option::is_none),
        "nothing went up"
    );
}

/// An HDR source's 16-bit planes from memory come out of an HDR program as they are; and of one
/// in the other transfer, white is white.
#[test]
fn an_hdr_source_goes_through() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (878, 4);
    let Some(mut g) = gpu(w, h) else { return };
    // Every legal 10-bit grey (and the last one again, to an even width).
    let y: Vec<u16> = (0..w * h)
        .map(|i| (64 + i % w).min(940) as u16)
        .map(|v| v << 6)
        .collect();
    let source = |transfer, y: Vec<u16>| {
        let mut f = Frame::black(w, h);
        let c = vec![128 << 8; w / 2 * h];
        f.color = hdr_colours(transfer);
        f.original = Some(Arc::new(Original {
            color: f.color,
            samples: Samples::Here([y, c.clone(), c]),
        }));
        Arc::new(f)
    };
    let ten = |v: &u16| (v + 32) >> 6;
    for transfer in [Transfer::Pq, Transfer::Hlg] {
        g.set_hdr(transfer);
        let s = alone(&source(transfer, y.clone()), w, h);
        g.compose(&s).unwrap();
        let (got, _) = g.take_hdr().expect("the HDR program");
        for (g, v) in got.iter().zip(&y) {
            assert_eq!(ten(g), v >> 6, "{transfer:?}");
        }
        assert!(got[w * h..].iter().all(|v| ten(v) == 512));
    }
    // HLG's white (75 % of the signal) in a PQ program.
    g.set_hdr(Transfer::Pq);
    let s = alone(&source(Transfer::Hlg, vec![721 << 6; w * h]), w, h);
    g.compose(&s).unwrap();
    let (got, _) = g.take_hdr().expect("the HDR program");
    assert!(got[..w * h].iter().all(|v| ten(v).abs_diff(573) <= 1));
}

/// An SDR picture in an HDR program is the same in its SDR copy, within a step.
#[test]
fn the_sdr_copy_is_the_sdr_picture() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (322, 91);
    let Some(mut g) = gpu(w, h) else { return };
    let a = Arc::new(muted(w, h, 3));
    for transfer in [Transfer::Pq, Transfer::Hlg] {
        g.set_hdr(transfer);
        let copy = g.compose(&alone(&a, w, h)).unwrap();
        assert!(apart(&copy, &a) <= 1, "{transfer:?}");
    }
}

/// A still is made light once; a new picture beside it alone is made.
#[test]
fn a_still_is_made_light_once() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(mut g) = gpu(w, h) else { return };
    let (a, b) = (grey(w, h, 50), grey(w, h, 90));
    let s = between(&a, &b, Kind::Mix, 0.5, (w, h));
    let first = g.compose(&s).unwrap();
    assert!(g.light_up(&s).unwrap().makes.is_empty());
    assert_eq!(g.compose(&s).unwrap(), first);
    let next = between(&a, &grey(w, h, 90), Kind::Mix, 0.5, (w, h));
    let lit = g.light_up(&next).unwrap();
    assert_eq!(lit.makes.len(), 1);
    assert_eq!(lit.at[0], Some(0), "the still stays where it is");
    // In another space both are made again.
    g.set_hdr(Transfer::Pq);
    assert_eq!(g.light_up(&s).unwrap().makes.len(), 2);
}

/// The coded way, SDR and HDR, makes the same after the linear one ran as before.
#[test]
fn the_coded_way_is_as_before_after_the_linear_one() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (320, 180);
    let Some(mut g) = gpu(w, h) else { return };
    let (a, b) = (Arc::new(wild(w, h)), Arc::new(muted(w, h, 1)));
    let s = between(&a, &b, Kind::Mix, 0.4, (w, h));
    for transfer in [Transfer::Sdr, Transfer::Pq] {
        g.set_hdr(transfer);
        g.mixing = Mixing::Coded;
        let before = (g.compose(&s).unwrap(), g.take_hdr());
        g.mixing = Mixing::Linear;
        let linear = g.compose(&s).unwrap();
        assert_ne!(linear, before.0);
        g.take_hdr();
        // (Twice: each of the two sets of pictures.)
        for _ in 0..2 {
            g.mixing = Mixing::Coded;
            let after = (g.compose(&s).unwrap(), g.take_hdr());
            assert!(after == before, "{transfer:?}");
        }
    }
}
