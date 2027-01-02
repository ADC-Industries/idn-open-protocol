use super::*;
use crate::compose;
use crate::frame::Ycc;

/// A GPU, or none: the test then skips (`IDN_SWITCHER_SOFTWARE_GPU`: a
/// software one will do).
fn gpu(w: usize, h: usize) -> Option<Gpu> {
    match Gpu::new(w, h) {
        Ok(g) => {
            eprintln!("GPU: {}", g.name);
            Some(g)
        }
        Err(e) => {
            idn_common::testing::skip("gpu", e);
            None
        }
    }
}

/// A picture with structure (gradients), so scaling and positions show.
fn pattern(w: usize, h: usize, seed: u8) -> Frame {
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    let [y, cb, cr] = f.planes_mut();
    for r in 0..h {
        for x in 0..w {
            y[r * w + x] = (16 + (x * 7 + r * 3 + seed as usize * 31) % 220) as u8;
        }
        for c in 0..cw {
            cb[r * cw + c] = (16 + (c * 5 + r + seed as usize * 17) % 224) as u8;
            cr[r * cw + c] = (16 + (c * 3 + r * 2 + seed as usize * 13) % 224) as u8;
        }
    }
    f
}

fn max_diff(a: &Frame, b: &Frame) -> u8 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let d = |x: &[u8], y: &[u8]| {
        x.iter()
            .zip(y)
            .map(|(p, q)| p.abs_diff(*q))
            .max()
            .unwrap_or(0)
    };
    d(a.y(), b.y())
        .max(d(a.cb(), b.cb()))
        .max(d(a.cr(), b.cr()))
}

/// The 8-bit program is read back while something wants it; an HDR frame whose 16-bit
/// pass ran skips it only while asked to; a frame without that pass (too large
/// for it) is read as before, to be made HDR on the CPU.
#[test]
fn the_8_bit_read_is_skipped_only_for_hdr_frames_when_asked() {
    // (gpu_only, hdr_frame, hdr_skips_8bit) → read
    assert!(reads_8bit(false, false, false));
    assert!(reads_8bit(false, false, true));
    assert!(reads_8bit(false, true, false));
    assert!(!reads_8bit(false, true, true));
    for (hdr_frame, skips) in [(false, false), (false, true), (true, false), (true, true)] {
        assert!(!reads_8bit(true, hdr_frame, skips));
    }
}

/// An HDR program's 16-bit picture stays on the GPU only where it is one there and nothing wants
/// its samples; else it is read, so that there is always something to send.
#[test]
fn an_hdr_program_is_read_unless_it_goes_out_from_the_gpu() {
    assert!(!reads_sixteen(true, true));
    assert!(reads_sixteen(true, false));
    assert!(reads_sixteen(false, true));
    assert!(reads_sixteen(false, false));
}

/// `gpu_ms`: the HDR program's copy counts as reading, not waiting, beside the 8-bit
/// program's own (an HDR program, or one read only for this machine's shared memory,
/// said `read` 0, lab); never a negative wait.
#[test]
fn the_hdr_copy_counts_as_reading() {
    // (waited, hdr_read, read) → (wait, read)
    assert_eq!(wait_and_read(5.0, 0.0, 1.5), (5.0, 1.5));
    assert_eq!(wait_and_read(5.0, 2.0, 0.0), (3.0, 2.0));
    assert_eq!(wait_and_read(5.0, 2.0, 1.0), (3.0, 3.0));
    assert_eq!(wait_and_read(1.0, 2.0, 0.0), (0.0, 2.0));
}

/// Luma wipes (§S.14) and a stinger's clip over the bus: the GPU's picture is the
/// CPU's to the bit.
#[test]
fn luma_wipes_and_stingers_as_on_the_cpu() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (1280, 720);
    let Some(mut g) = gpu(w, h) else { return };
    let a = Arc::new(pattern(w, h, 1));
    let b = Arc::new(pattern(w, h, 2));
    // A pattern of every level, across and down.
    let mut pat = pattern(w, h, 4);
    let py = pat.y_mut();
    for r in 0..h {
        for x in 0..w {
            py[r * w + x] = (16 + (x + r) * 219 / (w + h - 2)) as u8;
        }
    }
    let pat = Arc::new(pat);
    let bus = |p: &Arc<Frame>| Layer::fitted(p.clone(), w, h);
    for (soft, invert) in [(0.0, false), (0.15, false), (0.1, true)] {
        let kind = Kind::Luma {
            pattern: 0,
            soft,
            invert,
        };
        for t in [0.1, 0.5, 0.9] {
            let scene = Scene {
                width: w,
                height: h,
                program: bus(&a),
                transition: Some((bus(&b), kind, t)),
                ftb: 0.0,
                pattern: Some(bus(&pat)),
                stinger: None,
            };
            let gpu = g.compose(&scene).unwrap();
            let cpu = compose::luma(&a, &b, &pat, soft, invert, t);
            assert_eq!(max_diff(&gpu, &cpu), 0, "luma {soft} {invert} at {t}");
        }
    }
    // A stinger's clip with alpha over the program.
    let mut clip = pattern(w, h, 5);
    clip.a = Some((0..w * h).map(|i| ((i / w) * 255 / h) as u8).collect());
    let clip = Arc::new(clip);
    let scene = Scene {
        width: w,
        height: h,
        program: bus(&a),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: Some(bus(&clip)),
    };
    let gpu = g.compose(&scene).unwrap();
    let mut cpu = (*a).clone();
    compose::key(&mut cpu, &clip, 1.0);
    assert_eq!(max_diff(&gpu, &cpu), 0, "the stinger's clip keyed");
}

/// How far a zoomed (scaled) preview may differ between the GPU and the CPU.
const ZOOM_STEPS: u8 = 1;

#[test]
fn the_gpu_makes_what_the_cpu_makes() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (1280, 720);
    let Some(mut g) = gpu(w, h) else { return };
    let a = Arc::new(pattern(w, h, 1));
    let b = Arc::new(pattern(w, h, 2));
    let bus = |p: &Arc<Frame>| Layer::fitted(p.clone(), w, h);
    // Unscaled: the same to the bit, for every transition.
    let kinds = [
        Kind::Mix,
        Kind::Fade,
        Kind::Wipe(Direction::Left, 0.0),
        Kind::Wipe(Direction::Right, 0.1),
        Kind::Wipe(Direction::Down, 0.05),
        Kind::Wipe(Direction::Up, 0.0),
        Kind::Wipe(Direction::Circle, 0.1),
        Kind::Zoom,
    ];
    for kind in kinds {
        for t in [0.0, 0.25, 0.5, 0.8, 1.0] {
            let scene = Scene {
                width: w,
                height: h,
                program: bus(&a),
                transition: Some((bus(&b), kind, t)),
                ftb: 0.0,
                pattern: None,
                stinger: None,
            };
            let gpu = g.compose(&scene).unwrap();
            let cpu = compose::transition(&a, &b, kind, t);
            // (The circle's soft edge takes a square root, which GPUs round their own
            // way: within a step there.)
            // A zoom's preview is scaled: the GPU's scaler and the CPU's agree within a
            // step (as for scaled pictures, below).
            let allowed = match kind {
                Kind::Wipe(Direction::Circle, _) => 1,
                Kind::Zoom => ZOOM_STEPS,
                _ => 0,
            };
            assert!(
                max_diff(&gpu, &cpu) <= allowed,
                "{kind:?} at {t}: off by {}",
                max_diff(&gpu, &cpu)
            );
        }
    }
    // A stinger's clip with alpha half on keyed over the bus, and fade to black.
    let mut lower = pattern(w, h, 3);
    lower.a = Some((0..w * h).map(|i| ((i % w) * 255 / w) as u8).collect());
    let lower = Arc::new(lower);
    let scene = Scene {
        width: w,
        height: h,
        program: bus(&a),
        transition: None,
        ftb: 0.3,
        pattern: None,
        stinger: Some(bus(&lower)),
    };
    let gpu = g.compose(&scene).unwrap();
    let mut cpu = (*a).clone();
    compose::key(&mut cpu, &lower, 1.0);
    compose::to_black(&mut cpu, 0.3);
    assert_eq!(max_diff(&gpu, &cpu), 0, "key and fade to black");
    // Scaled: a 4:3 picture on a 1080p program, letterboxed: within a step.
    let (w2, h2) = (1920, 1080);
    let square = Arc::new(pattern(640, 480, 5));
    let scene = Scene {
        width: w2,
        height: h2,
        program: Layer::fitted(square.clone(), w2, h2),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let gpu = g.compose(&scene).unwrap();
    let cpu = square.fitted(w2, h2);
    let d = max_diff(&gpu, &cpu);
    assert!(d <= 1, "scaled: off by {d}");
    // Black bars where the 4:3 picture doesn't reach.
    assert_eq!(gpu.y()[540 * w2 + 10], 16);
}

/// Pictures shown below half size, whole and a part of one (a virtual shot), by whole
/// ratios and others: every sample averaged, on the GPU as on the CPU.
#[test]
fn small_pictures_are_averaged_as_on_the_cpu() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let big = Arc::new(pattern(1920, 1080, 6));
    let wide = Arc::new(pattern(2560, 900, 7));
    let part = (0.125f32, 0.25f32, 0.875f32, 0.95f32);
    let layers = [
        (Layer::fitted(big.clone(), w, h), big.fitted(w, h)),
        (Layer::fitted(wide.clone(), w, h), wide.fitted(w, h)),
        (
            Layer {
                pic: big.clone(),
                rect: (0, 0, w, h),
                crop: part,
            },
            big.scaled(
                (part.0 as f64, part.1 as f64, part.2 as f64, part.3 as f64),
                w,
                h,
            ),
        ),
    ];
    for (k, (program, cpu)) in layers.into_iter().enumerate() {
        let scene = Scene {
            width: w,
            height: h,
            program,
            transition: None,
            ftb: 0.0,
            pattern: None,
            stinger: None,
        };
        let d = max_diff(&g.compose(&scene).unwrap(), &cpu);
        assert!(d <= 1, "picture {k}: off by {d}");
    }
}

/// A zoom whose preview is not the program's shape (4:3 in 16:9), without and with alpha,
/// and a stinger's clip of another shape without alpha: the GPU makes what the CPU makes,
/// the preview's bars zoomed with it (they popped in at the end on the GPU) and the clip's
/// bars black over the bus.
#[test]
fn a_zoom_and_a_stinger_of_another_shape_as_on_the_cpu() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (1280, 720);
    let Some(mut g) = gpu(w, h) else { return };
    let a = Arc::new(pattern(w, h, 1));
    let opaque = Arc::new(pattern(480, 360, 2));
    let mut keyed = pattern(480, 360, 3);
    keyed.a = Some(
        (0..480 * 360)
            .map(|i| ((i % 480) * 255 / 480) as u8)
            .collect(),
    );
    let keyed = Arc::new(keyed);
    // (Scaled twice, into its bus and into the zoom: within two steps.)
    for (pic, name) in [(&opaque, "opaque"), (&keyed, "with alpha")] {
        for t in [0.3, 0.6, 0.9] {
            let scene = Scene {
                width: w,
                height: h,
                program: Layer::fitted(a.clone(), w, h),
                transition: Some((Layer::fitted(pic.clone(), w, h), Kind::Zoom, t)),
                ftb: 0.0,
                pattern: None,
                stinger: None,
            };
            let gpu = g.compose(&scene).unwrap();
            let cpu = compose::transition(&a, &pic.fitted(w, h), Kind::Zoom, t);
            let d = max_diff(&gpu, &cpu);
            assert!(d <= 2, "zoom {name} at {t}: off by {d}");
        }
    }
    // Near the end the opaque preview's left bar is black on both, not the program.
    let scene = Scene {
        width: w,
        height: h,
        program: Layer::fitted(a.clone(), w, h),
        transition: Some((Layer::fitted(opaque.clone(), w, h), Kind::Zoom, 0.9)),
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    assert_eq!(
        g.compose(&scene).unwrap().y()[360 * w + 100],
        16,
        "the bar zoomed"
    );
    // A stinger's clip of another shape without alpha: its bars cover the bus in black.
    let scene = Scene {
        width: w,
        height: h,
        program: Layer::fitted(a.clone(), w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: Some(Layer::fitted(opaque.clone(), w, h)),
    };
    let gpu = g.compose(&scene).unwrap();
    let mut cpu = (*a).clone();
    compose::key(&mut cpu, &opaque.fitted(w, h), 1.0);
    let d = max_diff(&gpu, &cpu);
    assert!(d <= 1, "the stinger's clip: off by {d}");
    assert_eq!(gpu.y()[360 * w + 10], 16, "its bar black");
}

/// Inputs that came as coefficients (perf queue 2b), 4:2:2 and 4:2:0 (NDI's pictures
/// above 1080p), odd sizes too: the program is the CPU's decode of them, to the bit
/// in f64.
#[test]
fn coefficient_inputs_come_out_as_the_cpu_decodes() {
    let _one = crate::GPU_TESTS.lock_ok();
    use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
    use idn_open_protocol::shq::{
        Fourcc, Limits, Picture, Plane, VideoParams, decode_coefficients,
    };
    for (w, h, fourcc) in [
        (1280, 720, Fourcc::Shq2),
        (1280, 720, Fourcc::Shq0),
        (722, 301, Fourcc::Shq0),
    ] {
        let Some(mut g) = gpu(w, h) else { return };
        let src = pattern(w, h, 6);
        let cw = Frame::chroma_width(w);
        // 4:2:0: every other chroma row.
        let chroma = |p: &[u8]| -> Vec<u8> {
            match fourcc {
                Fourcc::Shq0 => (0..h.div_ceil(2))
                    .flat_map(|r| p[2 * r * cw..][..cw].iter().copied())
                    .collect(),
                _ => p.to_vec(),
            }
        };
        let ch = if fourcc == Fourcc::Shq0 {
            h.div_ceil(2)
        } else {
            h
        };
        let plane = |width, height, data| Plane {
            width,
            height,
            data,
        };
        let planes = vec![
            plane(w, h, src.y().to_vec()),
            plane(cw, ch, chroma(src.cb())),
            plane(cw, ch, chroma(src.cr())),
        ];
        let payload = encode(
            &EncodeInput {
                fourcc,
                width: w,
                height: h,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 92,
                ..Default::default()
            },
        );
        let vp = VideoParams {
            fourcc: if fourcc == Fourcc::Shq0 {
                *b"SHQ0"
            } else {
                *b"SHQ2"
            },
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        let pic = Arc::new(Frame::from_owned(Picture::from_coefficients(c)));
        let scene = Scene {
            width: w,
            height: h,
            program: Layer::fitted(pic.clone(), w, h),
            transition: None,
            ftb: 0.0,
            pattern: None,
            stinger: None,
        };
        let gpu = g.compose(&scene).unwrap();
        let d = max_diff(&gpu, &pic.pixels());
        let allowed = match g.precision() {
            crate::idct::Precision::F64 => 0,
            crate::idct::Precision::F32 => 1,
        };
        assert!(d <= allowed, "{fourcc:?} {w}x{h}: off by {d}");
    }
}

/// Two cameras as coefficients in one frame (a dissolve between them): each
/// reconstructed from its own words. `pack_into` counted the second picture's
/// offsets from its own start, so it was made from the first's.
#[test]
fn two_coefficient_pictures_in_one_frame() {
    let _one = crate::GPU_TESTS.lock_ok();
    use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
    use idn_open_protocol::shq::{
        Fourcc, Limits, Picture, Plane, VideoParams, decode_coefficients,
    };
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let cw = Frame::chroma_width(w);
    let coefs = |seed: u8| {
        let src = pattern(w, h, seed);
        let plane = |width, data| Plane {
            width,
            height: h,
            data,
        };
        let planes = vec![
            plane(w, src.y().to_vec()),
            plane(cw, src.cb().to_vec()),
            plane(cw, src.cr().to_vec()),
        ];
        let payload = encode(
            &EncodeInput {
                fourcc: Fourcc::Shq2,
                width: w,
                height: h,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 92,
                ..Default::default()
            },
        );
        let vp = VideoParams {
            fourcc: *b"SHQ2",
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        Arc::new(Frame::from_owned(Picture::from_coefficients(c)))
    };
    let (a, b) = (coefs(1), coefs(7));
    let scene = Scene {
        width: w,
        height: h,
        program: Layer::fitted(a.clone(), w, h),
        transition: Some((Layer::fitted(b.clone(), w, h), Kind::Mix, 0.5)),
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let gpu = g.compose(&scene).unwrap();
    let cpu = compose::transition(&a.pixels(), &b.pixels(), Kind::Mix, 0.5);
    let allowed = match g.precision() {
        crate::idct::Precision::F64 => 1,
        crate::idct::Precision::F32 => 2,
    };
    let d = max_diff(&gpu, &cpu);
    assert!(d <= allowed, "off by {d}");
}

#[test]
fn pipelined_frames_come_one_behind() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let pics: Vec<Arc<Frame>> = (0..4)
        .map(|k| Arc::new(Frame::solid(w, h, Ycc(40 + 40 * k, 128, 128))))
        .collect();
    let scene = |p: &Arc<Frame>| Scene {
        width: w,
        height: h,
        program: Layer::fitted(p.clone(), w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let mut f = Frame::black(1, 1);
    assert!(
        !g.compose_next(&scene(&pics[0]), &mut f).unwrap(),
        "nothing yet"
    );
    for k in 1..4 {
        assert!(g.compose_next(&scene(&pics[k]), &mut f).unwrap());
        assert_eq!(f, *pics[k - 1], "frame {k} gives frame {}", k - 1);
    }
    // Waiting for one drains what is in flight.
    g.compose_into(&scene(&pics[0]), &mut f).unwrap();
    assert_eq!(f, *pics[0]);
}

/// A program left to its receivers comes out with its sizes and no samples; each is read later,
/// from where the GPU wrote it, as it was composed, while the compositor goes on: also the
/// oldest, once more were made than there are buffers to compose into. The GPU has it meanwhile.
#[test]
fn a_program_read_later_is_the_one_composed() {
    use idn_open_protocol::picture::SamplesLater as _;
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let pics: Vec<Arc<Frame>> = (0..4)
        .map(|k| Arc::new(Frame::solid(w, h, Ycc(40 + 40 * k, 128, 128))))
        .collect();
    g.read_later = true;
    g.share_program = true;
    let mut f = Frame::black(1, 1);
    let mut left = Vec::new();
    for (k, p) in pics.iter().enumerate() {
        let scene = Scene {
            width: w,
            height: h,
            program: Layer::fitted(p.clone(), w, h),
            transition: None,
            ftb: 0.0,
            pattern: None,
            stinger: None,
        };
        if g.compose_next(&scene, &mut f).unwrap() {
            assert!(f.y().is_empty(), "frame {k}: not read here");
            assert!(g.program_on_gpu().is_some());
            left.push(g.take_read_later().expect("left to be read"));
            assert!(g.take_read_later().is_none(), "once");
        }
    }
    assert_eq!((left.len(), g.read_backs()), (3, 0));
    for (from, p) in left.iter().zip(&pics) {
        let mut planes = [p.y(), p.cb(), p.cr()].map(|s| vec![0u8; s.len()]);
        let mut places: Vec<&mut [u8]> = planes.iter_mut().map(|p| &mut p[..]).collect();
        assert!(from.there() && from.read(&mut places));
        assert_eq!(
            [&planes[0][..], &planes[1], &planes[2]],
            [p.y(), p.cb(), p.cr()]
        );
    }
    assert_eq!(g.read_backs(), 3);
}

/// Without the extra frame each comes out of the turn it went in. One the GPU isn't done with is
/// read in the turn after, and so are those after it until the GPU has been quick for as many
/// turns as set (here three); and what is read out after a change to the pipeline and back is
/// never an old one.
#[test]
fn a_frame_composed_in_its_own_turn_is_that_frame() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let pics: Vec<Arc<Frame>> = (0..5)
        .map(|k| Arc::new(Frame::solid(w, h, Ycc(40 + 40 * k, 128, 128))))
        .collect();
    let scene = |p: &Arc<Frame>| Scene {
        width: w,
        height: h,
        program: Layer::fitted(p.clone(), w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let long = Duration::from_secs(1);
    let mut own = OwnTurn::new(3, 3600);
    let mut f = Frame::black(1, 1);
    for (k, p) in pics.iter().enumerate() {
        let came = g.compose_now(&scene(p), &mut f, long, &mut own, false);
        assert_eq!(came, Ok(Came::This));
        assert_eq!(f, **p, "frame {k}");
    }
    // One left there (as one the GPU wasn't done with is), overtaken by the next.
    assert_eq!(g.compose_next(&scene(&pics[0]), &mut f), Ok(false));
    assert_eq!(
        g.compose_now(&scene(&pics[1]), &mut f, long, &mut own, false),
        Ok(Came::This)
    );
    assert_eq!(f, *pics[1]);
    // No time to look: whatever is read out is said as what it is.
    let mut left = None;
    for (k, p) in pics.iter().enumerate() {
        let came = g.compose_now(&scene(p), &mut f, Duration::ZERO, &mut own, false);
        match came.unwrap() {
            Came::This => {
                assert_eq!(f, **p, "frame {k}");
                left = None;
            }
            Came::Before => {
                let before = left.replace(k).expect("one was left there");
                assert_eq!(f, *pics[before], "frame {k}");
            }
            Came::Nothing => assert_eq!(left.replace(k), None, "frame {k}"),
        }
    }
    assert_eq!(g.take_last(&mut f), Ok(left.is_some()));
    // One left there by a busy GPU, quick from then on: two come a turn late, the third itself.
    assert_eq!(g.compose_next(&scene(&pics[0]), &mut f), Ok(false));
    own.busy();
    for (k, out) in [(1, 0), (2, 1), (3, 3), (4, 4)] {
        let came = g.compose_now(&scene(&pics[k]), &mut f, long, &mut own, false);
        assert_eq!(came == Ok(Came::This), out == k, "frame {k}");
        assert_eq!(f, *pics[out], "frame {k}");
    }
}

/// `want` (4:2:2) kept on `hand`'s device, as an input keeps its pictures.
fn kept_on(hand: &idn_open_protocol::gpu::GpuHandIn, want: &Frame) -> Frame {
    kept_as(hand, want, idn_open_protocol::picture::Depth::Eight)
}

/// `want` (4:2:2, with its alpha if it has one) kept on `hand`'s device in samples of `depth`,
/// the 16-bit ones a little under a half off its levels.
fn kept_as(
    hand: &idn_open_protocol::gpu::GpuHandIn,
    want: &Frame,
    depth: idn_open_protocol::picture::Depth,
) -> Frame {
    use idn_open_protocol::shq::Fourcc;
    let layout = match want.a {
        Some(_) => Fourcc::Shq7,
        None => Fourcc::Shq2,
    };
    let desc = PictureDesc {
        depth,
        bits: 8 * depth.bytes() as u8,
        ..PictureDesc::eight(layout, want.width as u32, want.height as u32)
    };
    let (planes, size) = idn_open_protocol::gpu::slot_layout(&desc.plane_sizes(), depth);
    let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("an input's picture"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: true,
    });
    let mut bytes = vec![0u8; size as usize];
    let alpha = want.a.as_deref().unwrap_or_default();
    let sample = depth.bytes() as usize;
    for (p, src) in planes.iter().zip([want.y(), want.cb(), want.cr(), alpha]) {
        let pw = p.width as usize;
        for (k, v) in src.iter().enumerate() {
            let at = p.offset as usize + k / pw * p.row_bytes as usize + k % pw * sample;
            // (Little-endian: the level in the upper byte.)
            let wide = [if *v < 255 { 100 } else { 0 }, *v];
            bytes[at..at + sample].copy_from_slice(&wide[2 - sample..]);
        }
    }
    buffer
        .slice(..)
        .get_mapped_range_mut()
        .unwrap()
        .copy_from_slice(&bytes);
    buffer.unmap();
    let picture = GpuPicture::new(Arc::new(buffer), planes, desc);
    Frame::on_gpu(picture, hand.clone(), Arc::default())
}

/// A picture with alpha kept on the GPU, of 8 or 16 bits a sample, is taken from there, its
/// alpha too: a scene keyed by it, and a stinger's clip over the program, are those of the
/// same picture in memory.
#[test]
fn a_keyed_picture_on_the_gpu_is_taken_there() {
    use crate::scene::{Item, ItemSource};
    use idn_open_protocol::picture::Depth;
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let hand = g.hand_in();
    let mut here = pattern(w, h, 3);
    here.a = Some((0..w * h).map(|k| (k % w * 255 / (w - 1)) as u8).collect());
    let here = Arc::new(here);
    let under = Arc::new(pattern(w, h, 6));
    let items = [0, 1].map(|id| Item {
        source: ItemSource::Input(id),
        ..Item::default()
    });
    let mut scenes = g.scene_drawer();
    let mut both = |keyed: &Arc<Frame>| {
        let pic = |id: u32| {
            Some(if id == 0 {
                under.clone()
            } else {
                keyed.clone()
            })
        };
        let scene = scenes.render(w, h, &items, &pic, true, false).unwrap();
        let bus = |p: &Arc<Frame>| Layer::fitted(p.clone(), w, h);
        let program = g
            .compose(&Scene {
                width: w,
                height: h,
                program: bus(&under),
                transition: Some((bus(&under), Kind::Stinger(0), 0.25)),
                ftb: 0.0,
                pattern: None,
                stinger: Some(bus(keyed)),
            })
            .unwrap();
        ((*scene).clone(), program)
    };
    let (scene, program) = both(&here);
    assert!(max_diff(&scene, &under) > 0 && max_diff(&program, &under) > 0);
    for depth in [Depth::Eight, Depth::Sixteen] {
        let there = Arc::new(kept_as(&hand, &here, depth));
        assert!(there.a.as_ref().is_some_and(Vec::is_empty));
        let place = layout_of(&there, false);
        let mut ways = PictureUpload::new(hand.clone(), crate::idct::Precision::F32);
        assert!(matches!(ways.add(&there, 0, place, false), Way::OnGpu));
        let (s, p) = both(&there);
        assert_eq!(max_diff(&s, &scene), 0, "{depth:?}: a scene");
        assert_eq!(max_diff(&p, &program), 0, "{depth:?}: a stinger");
    }
}

/// A compositor made again on the first one's device (the frame clock started again after
/// a panic, a lab check) composes a picture kept on that device, made for the first one:
/// a compositor on a device of its own has to read it back first (its bind group can't
/// refer to a buffer its device doesn't have).
#[test]
fn a_compositor_made_again_takes_the_first_ones_gpu_pictures() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(first) = gpu(w, h) else { return };
    let (seed, hand) = (first.seed(), first.hand_in());
    let want = pattern(w, h, 4);
    let pic = Arc::new(kept_on(&hand, &want));
    // The first compositor gone, as with the clock thread that panicked.
    drop(first);
    // By the engine's own path (as its clock makes it after a restart); one whose GPU
    // failed before stays on the CPU.
    let seed = Ok(seed);
    let mut again = crate::engine::gpu_from(Some(&seed), None, w, h).unwrap();
    assert!(crate::engine::gpu_from(Some(&Err("failed".into())), None, w, h).is_err());
    let scene = Scene {
        width: w,
        height: h,
        program: Layer::fitted(pic, w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let out = again.compose(&scene).unwrap();
    assert_eq!(
        max_diff(&out, &want),
        0,
        "the picture on the first device composed"
    );
}

/// A compositor on a new device (the GPU made again after it failed) takes what the sources
/// still show from before: a picture kept on the other device, read back (its buffer failed
/// the new device), and one here in 4:2:0, as the CPU compositor kept it, put up as 4:2:2.
#[test]
fn a_compositor_on_a_new_device_takes_the_pictures_from_before() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let (Some(first), Some(mut again)) = (gpu(w, h), gpu(w, h)) else {
        return;
    };
    let want = pattern(w, h, 4);
    let there = kept_on(&first.hand_in(), &want);
    let halved = want.clone().into_420();
    let doubled = halved.clone().into_422();
    for (pic, want, what) in [
        (there, &want, "on the other device"),
        (halved, &doubled, "4:2:0 in memory"),
    ] {
        let scene = Scene {
            width: w,
            height: h,
            program: Layer::fitted(Arc::new(pic), w, h),
            transition: None,
            ftb: 0.0,
            pattern: None,
            stinger: None,
        };
        let out = again.compose(&scene).unwrap();
        assert_eq!(max_diff(&out, want), 0, "{what}");
    }
}

/// Composed in 4:2:0 (§S.2a): every transition is the 4:2:2 composite with each pair of
/// chroma rows averaged (as the encoders' down step), within the steps the 4:2:2
/// comparison allows; written as 4:2:2 (the up-conversion in the same pass), the same
/// rows doubled.
#[test]
fn composes_in_420_as_the_cpu_averages_down() {
    let _one = crate::GPU_TESTS.lock_ok();
    // (An odd height: the last chroma row alone.)
    for (w, h) in [(1280, 720), (640, 361)] {
        let Some(mut g) = gpu(w, h) else { return };
        let a = Arc::new(pattern(w, h, 1));
        let b = Arc::new(pattern(w, h, 2));
        let bus = |p: &Arc<Frame>| Layer::fitted(p.clone(), w, h);
        let kinds = [
            Kind::Mix,
            Kind::Fade,
            Kind::Wipe(Direction::Left, 0.0),
            Kind::Wipe(Direction::Down, 0.05),
            Kind::Wipe(Direction::Circle, 0.1),
            Kind::Zoom,
        ];
        for kind in kinds {
            for t in [0.0, 0.3, 0.5, 1.0] {
                let scene = Scene {
                    width: w,
                    height: h,
                    program: bus(&a),
                    transition: Some((bus(&b), kind, t)),
                    ftb: 0.0,
                    pattern: None,
                    stinger: None,
                };
                let cpu = compose::transition(&a, &b, kind, t);
                let allowed = match kind {
                    Kind::Wipe(Direction::Circle, _) => 1,
                    Kind::Zoom => ZOOM_STEPS,
                    _ => 0,
                };
                g.out_chroma = OutChroma::S420;
                let gpu = g.compose(&scene).unwrap();
                assert_eq!(gpu.sampling, Sampling::S420, "{kind:?}");
                assert_eq!(gpu.cb().len(), Frame::chroma_width(w) * h.div_ceil(2));
                let want = cpu.clone().into_420();
                let d = max_diff(&gpu, &want);
                assert!(d <= allowed, "4:2:0 {w}x{h} {kind:?} at {t}: off by {d}");
                g.out_chroma = OutChroma::S420As422;
                let gpu = g.compose(&scene).unwrap();
                assert_eq!(gpu.sampling, Sampling::S422, "{kind:?}");
                let d = max_diff(&gpu, &want.into_422());
                assert!(d <= allowed, "4:2:0 as 4:2:2 {kind:?} at {t}: off by {d}");
            }
        }
        // A key and fade to black, likewise.
        let mut lower = pattern(w, h, 3);
        lower.a = Some((0..w * h).map(|i| ((i % w) * 255 / w) as u8).collect());
        let scene = Scene {
            width: w,
            height: h,
            program: bus(&a),
            transition: None,
            ftb: 0.3,
            pattern: None,
            stinger: Some(bus(&Arc::new(lower.clone()))),
        };
        let mut cpu = (*a).clone();
        compose::key(&mut cpu, &lower, 1.0);
        compose::to_black(&mut cpu, 0.3);
        g.out_chroma = OutChroma::S420;
        let gpu = g.compose(&scene).unwrap();
        assert_eq!(max_diff(&gpu, &cpu.into_420()), 0, "key and fade in 4:2:0");
    }
}

/// A 4:2:0 picture (SpeedHQ 4:2:0 coefficients, as NDI sends above 1080p) at the
/// program's size, composed in 4:2:0: its own chroma rows come out as they are (no
/// doubling and averaging back), to the bit in f64; odd sizes too.
#[test]
fn a_420_picture_passes_through_a_420_program() {
    let _one = crate::GPU_TESTS.lock_ok();
    use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
    use idn_open_protocol::shq::{
        Fourcc, Limits, Picture, Plane, VideoParams, decode_coefficients,
    };
    for (w, h) in [(1280, 720), (722, 301)] {
        let Some(mut g) = gpu(w, h) else { return };
        let src = pattern(w, h, 6);
        let (cw, ch) = (Frame::chroma_width(w), h.div_ceil(2));
        let half = |p: &[u8]| -> Vec<u8> {
            (0..ch)
                .flat_map(|r| p[2 * r * cw..][..cw].iter().copied())
                .collect()
        };
        let plane = |width, height, data| Plane {
            width,
            height,
            data,
        };
        let planes = vec![
            plane(w, h, src.y().to_vec()),
            plane(cw, ch, half(src.cb())),
            plane(cw, ch, half(src.cr())),
        ];
        let payload = encode(
            &EncodeInput {
                fourcc: Fourcc::Shq0,
                width: w,
                height: h,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 92,
                ..Default::default()
            },
        );
        let vp = VideoParams {
            fourcc: *b"SHQ0",
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        let pic = Arc::new(Frame::from_owned(Picture::from_coefficients(c)));
        let scene = Scene {
            width: w,
            height: h,
            program: Layer::fitted(pic.clone(), w, h),
            transition: None,
            ftb: 0.0,
            pattern: None,
            stinger: None,
        };
        g.out_chroma = OutChroma::S420;
        let gpu = g.compose(&scene).unwrap();
        assert_eq!(gpu.sampling, Sampling::S420);
        // The CPU's decode (rows doubled) taken down again: its own rows.
        let want = pic.pixels().into_420();
        let allowed = match g.precision() {
            crate::idct::Precision::F64 => 0,
            crate::idct::Precision::F32 => 1,
        };
        let d = max_diff(&gpu, &want);
        assert!(d <= allowed, "{w}x{h}: off by {d}");
        // And as 4:2:2 again (an output that needs it): the same picture as before.
        g.out_chroma = OutChroma::S422;
        let gpu = g.compose(&scene).unwrap();
        let d = max_diff(&gpu, &pic.pixels());
        assert!(d <= allowed, "{w}x{h} back in 4:2:2: off by {d}");
    }
}

/// The mode changed between pipelined frames: each frame comes out wholly in the chroma
/// it went in with (a clean switch at a picture's boundary).
#[test]
fn a_chroma_switch_between_pipelined_frames_is_clean() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    let pics: Vec<Arc<Frame>> = (0..5).map(|k| Arc::new(pattern(w, h, k as u8))).collect();
    let scene = |p: &Arc<Frame>| Scene {
        width: w,
        height: h,
        program: Layer::fitted(p.clone(), w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let modes = [
        OutChroma::S422,
        OutChroma::S420,
        OutChroma::S420,
        OutChroma::S420As422,
        OutChroma::S422,
    ];
    let mut f = Frame::black(1, 1);
    g.out_chroma = modes[0];
    assert!(!g.compose_next(&scene(&pics[0]), &mut f).unwrap());
    for k in 1..5 {
        g.out_chroma = modes[k];
        assert!(g.compose_next(&scene(&pics[k]), &mut f).unwrap());
        let before = (*pics[k - 1]).clone();
        let want = match modes[k - 1] {
            OutChroma::S422 => before,
            OutChroma::S420 => before.into_420(),
            OutChroma::S420As422 => before.into_420().into_422(),
        };
        assert_eq!(f.sampling, want.sampling, "frame {}", k - 1);
        assert_eq!(f, want, "frame {} as it went in", k - 1);
    }
}

/// §S.2a: the CPU compositor in 4:2:0 (a run without a GPU) makes what the GPU's 4:2:0
/// compositor makes from the same pictures: the GPU's 4:2:2 layers, the CPU's their 4:2:0
/// form (as a decoded 4:2:0 picture is kept there), within the steps the 4:2:2 comparison
/// allows. (The zoom's preview alike all the way down: the GPU scales it from its 4:2:2
/// rows, the CPU from its 4:2:0 half.)
#[test]
fn the_cpu_in_420_makes_what_the_gpu_makes_in_420() {
    let _one = crate::GPU_TESTS.lock_ok();
    use crate::frame::varied;
    // (An odd height: the last chroma row alone.)
    for (w, h) in [(1280, 720), (640, 361)] {
        let Some(mut g) = gpu(w, h) else { return };
        g.out_chroma = OutChroma::S420;
        let bus = |p: &Arc<Frame>| Layer::fitted(p.clone(), w, h);
        let kinds = [
            Kind::Mix,
            Kind::Fade,
            Kind::Wipe(Direction::Left, 0.0),
            Kind::Wipe(Direction::Down, 0.05),
            Kind::Wipe(Direction::Circle, 0.1),
            Kind::Zoom,
        ];
        for kind in kinds {
            let flat = kind == Kind::Zoom;
            let a = Arc::new(varied(w, h, 1, flat));
            let b = Arc::new(varied(w, h, 2, flat));
            let (a4, b4) = ((*a).clone().into_420(), (*b).clone().into_420());
            for t in [0.0, 0.3, 0.5, 1.0] {
                let scene = Scene {
                    width: w,
                    height: h,
                    program: bus(&a),
                    transition: Some((bus(&b), kind, t)),
                    ftb: 0.0,
                    pattern: None,
                    stinger: None,
                };
                let gpu = g.compose(&scene).unwrap();
                let cpu = compose::transition(&a4, &b4, kind, t);
                assert_eq!(
                    (gpu.sampling, cpu.sampling),
                    (Sampling::S420, Sampling::S420)
                );
                let allowed = match kind {
                    Kind::Wipe(Direction::Circle, _) => 1,
                    Kind::Zoom => ZOOM_STEPS,
                    _ => 0,
                };
                let d = max_diff(&gpu, &cpu);
                assert!(d <= allowed, "{w}x{h} {kind:?} at {t}: off by {d}");
            }
        }
        // A key and fade to black over a 4:2:0 program.
        let a = Arc::new(varied(w, h, 3, false));
        let mut lower = varied(w, h, 4, false);
        lower.a = Some((0..w * h).map(|i| ((i % w) * 255 / w) as u8).collect());
        let scene = Scene {
            width: w,
            height: h,
            program: bus(&a),
            transition: None,
            ftb: 0.3,
            pattern: None,
            stinger: Some(bus(&Arc::new(lower.clone()))),
        };
        let gpu = g.compose(&scene).unwrap();
        let mut cpu = (*a).clone().into_420();
        compose::key(&mut cpu, &lower, 1.0);
        compose::to_black(&mut cpu, 0.3);
        assert_eq!(max_diff(&gpu, &cpu), 0, "{w}x{h} key and fade in 4:2:0");
    }
}

/// How far the GPU's HDR program may be from the CPU's, in 16-bit steps: the CPU's tables
/// are within a 10-bit step (64) of the exact sums for Y, two (128) for Cb and Cr (each
/// the average of two pixels' rounded values), as `color::to_hdr`'s own tests allow; the
/// GPU (`lift.wgsl`) computes the exact sums in f32.
const HDR_Y_STEPS: u16 = 64;
/// See [`HDR_Y_STEPS`].
const HDR_C_STEPS: u16 = 128;

/// The HDR program (R.24, §S.34) made on the GPU (each picture lifted by `lift.wgsl`,
/// composed in 16 bits, read back as P216) against the CPU's (the 8-bit program made HDR
/// by `color::to_hdr::ToHdr`, as the HDR sender does), for the same varied picture, PQ and
/// HLG: every sample within [`HDR_Y_STEPS`] / [`HDR_C_STEPS`].
#[test]
fn the_gpu_makes_the_hdr_program_the_cpu_makes() {
    use crate::frame::varied;
    use idn_open_protocol::color::Transfer;
    use idn_open_protocol::color::to_hdr::ToHdr;
    let _one = crate::GPU_TESTS.lock_ok();
    // (An odd height: the last row alone.)
    for (w, h) in [(1280, 720), (640, 361)] {
        let Some(mut g) = gpu(w, h) else { return };
        let a = Arc::new(varied(w, h, 5, false));
        let scene = Scene {
            width: w,
            height: h,
            program: Layer::fitted(a.clone(), w, h),
            transition: None,
            ftb: 0.0,
            pattern: None,
            stinger: None,
        };
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            g.set_hdr(transfer);
            g.compose(&scene).unwrap();
            let Some((gpu, is_420)) = g.take_hdr() else {
                // (Its 16-bit pictures more than this GPU's buffers take: made on the CPU.)
                idn_common::testing::skip(
                    "gpu-feature",
                    format!("{w}x{h} {transfer:?}: no HDR program on this GPU"),
                );
                continue;
            };
            assert!(!is_420, "P216 unless asked for 4:2:0");
            let cpu = ToHdr::new(transfer, 203.0).picture(a.y(), a.cb(), a.cr(), w, h, 4);
            assert_eq!(gpu.len(), cpu.len(), "{w}x{h} {transfer:?}: P216's size");
            let worst = |r: std::ops::Range<usize>| {
                gpu[r.clone()]
                    .iter()
                    .zip(&cpu[r])
                    .map(|(p, q)| p.abs_diff(*q))
                    .max()
                    .unwrap_or(0)
            };
            let (y, c) = (worst(0..w * h), worst(w * h..2 * w * h));
            assert!(y <= HDR_Y_STEPS, "{w}x{h} {transfer:?}: Y off by {y}");
            assert!(c <= HDR_C_STEPS, "{w}x{h} {transfer:?}: Cb Cr off by {c}");
        }
    }
}

/// The HDR program written 4:2:0 (P016, §S.2a) is the P216 one with each pair of chroma
/// rows averaged, rounded up, to the bit (as idn-ffmpeg's P010 writer takes P216 down):
/// a still picture and a mix under way, PQ and HLG, an odd height too. The 8-bit pass
/// stays 4:2:2 meanwhile (its pictures go up 4:2:2 to be lifted).
#[test]
fn the_hdr_program_in_420_is_p216_averaged_down() {
    use crate::frame::varied;
    use idn_open_protocol::color::Transfer;
    let _one = crate::GPU_TESTS.lock_ok();
    for (w, h) in [(1280, 720), (640, 361)] {
        let Some(mut g) = gpu(w, h) else { return };
        let a = Arc::new(varied(w, h, 5, false));
        let b = Arc::new(pattern(w, h, 2));
        let scenes = [None, Some(0.4)].map(|t| Scene {
            width: w,
            height: h,
            program: Layer::fitted(a.clone(), w, h),
            transition: t.map(|t| (Layer::fitted(b.clone(), w, h), Kind::Mix, t)),
            ftb: 0.0,
            pattern: None,
            stinger: None,
        });
        for transfer in [Transfer::Pq, Transfer::Hlg] {
            g.set_hdr(transfer);
            // (The 8-bit pass asked for 4:2:0: an HDR program's stays 4:2:2.)
            g.out_chroma = OutChroma::S420;
            for scene in &scenes {
                g.hdr_420 = false;
                let eight = g.compose(scene).unwrap();
                assert_eq!(eight.sampling, Sampling::S422, "the 8-bit pass");
                let Some((p216, false)) = g.take_hdr() else {
                    idn_common::testing::skip(
                        "gpu-feature",
                        format!("{w}x{h} {transfer:?}: no HDR program on this GPU"),
                    );
                    return;
                };
                g.hdr_420 = true;
                g.compose(scene).unwrap();
                let (p016, is_420) = g.take_hdr().expect("the HDR program again");
                assert!(is_420, "written 4:2:0");
                let n = w * h;
                let ch = h.div_ceil(2);
                assert_eq!(p016.len(), n + w * ch, "{w}x{h} {transfer:?}: P016's size");
                assert_eq!(&p016[..n], &p216[..n], "{w}x{h} {transfer:?}: luma");
                let c = &p216[n..];
                for r in 0..ch {
                    let (r0, r1) = (2 * r * w, (2 * r + 1).min(h - 1) * w);
                    for i in 0..w {
                        let want = (c[r0 + i] as u32 + c[r1 + i] as u32).div_ceil(2) as u16;
                        assert_eq!(
                            p016[n + r * w + i],
                            want,
                            "{w}x{h} {transfer:?}: chroma row {r}, sample {i}"
                        );
                    }
                }
            }
        }
        g.out_chroma = OutChroma::S422;
    }
}

/// A frame that is done is taken; one that isn't leaves the turn out, until the GPU has
/// had its time and counts as failed.
#[test]
fn a_turn_goes_by_until_the_gpu_is_given_up() {
    let ms = Duration::from_millis;
    assert_eq!(turn(true, ms(1), WAIT), Turn::Go);
    // (Done late is done.)
    assert_eq!(turn(true, ms(5000), WAIT), Turn::Go);
    assert_eq!(turn(false, ms(16), WAIT), Turn::Late);
    assert_eq!(turn(false, ms(1999), WAIT), Turn::Late);
    assert_eq!(turn(false, ms(2000), WAIT), Turn::Stuck);
}

/// With nothing in flight, or once the frame in flight is done, a turn goes on; the frame
/// is still there to be read.
#[test]
fn a_frame_done_is_not_behind() {
    let _one = crate::GPU_TESTS.lock_ok();
    let (w, h) = (640, 360);
    let Some(mut g) = gpu(w, h) else { return };
    assert_eq!(g.behind(Duration::ZERO), Ok(false));
    let pic = Arc::new(Frame::solid(w, h, Ycc(90, 128, 128)));
    let scene = Scene {
        width: w,
        height: h,
        program: Layer::fitted(pic.clone(), w, h),
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    };
    let mut f = Frame::black(1, 1);
    assert!(!g.compose_next(&scene, &mut f).unwrap());
    assert_eq!(g.behind(WAIT), Ok(false));
    assert!(g.take_last(&mut f).unwrap());
    assert_eq!(f, *pic);
}

#[test]
fn planes_lie_one_after_another_on_whole_words() {
    // 6x3: 18 bytes of luma, 9 of each chroma, each start on 4 bytes.
    let mut f = Frame::black(6, 3);
    assert_eq!(layout_of(&f, false), ([0, 20, 32, 44], 44));
    let at: Vec<_> = upload::planes_at(&f, [0, 20, 32, 44])
        .map(|(at, d)| (at, d.len()))
        .collect();
    assert_eq!(at, [(0, 18), (20, 9), (32, 9)]);
    // Alpha has its place after them; an empty plane (a placeholder's) isn't written.
    f.a = Some(vec![255; 18]);
    assert_eq!(layout_of(&f, false), ([0, 20, 32, 44], 64));
    assert_eq!(upload::planes_at(&f, [0, 20, 32, 44]).count(), 4);
    f.a = Some(Vec::new());
    assert_eq!(upload::planes_at(&f, [0, 20, 32, 44]).count(), 3);
}

#[test]
fn the_queue_is_given_whole_words() {
    assert_eq!(upload::whole_words(&[]), (&[][..], None));
    assert_eq!(
        upload::whole_words(&[1, 2, 3, 4]),
        (&[1, 2, 3, 4][..], None)
    );
    assert_eq!(
        upload::whole_words(&[1, 2, 3, 4, 5]),
        (&[1, 2, 3, 4][..], Some([5, 0, 0, 0]))
    );
    assert_eq!(upload::whole_words(&[7, 8]), (&[][..], Some([7, 8, 0, 0])));
}
