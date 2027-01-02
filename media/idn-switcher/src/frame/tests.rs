use super::*;

/// A 1080p 4:2:0 picture into the compositor's 4:2:2 (the CPU path's cost per input
/// picture). `cargo test -p idn-switcher --release from_picture_420_speed -- --nocapture`
#[test]
fn from_picture_420_speed() {
    let (w, h) = (1920usize, 1080usize);
    let (cw, ch) = (w / 2, h / 2);
    let plane = |pw: usize, ph: usize| Plane {
        width: pw,
        height: ph,
        data: (0..pw * ph).map(|i| (i % 251) as u8).collect(),
    };
    let p = Picture {
        fourcc: Fourcc::Shq0,
        width: w,
        height: h,
        format: idn_open_protocol::shq::Format::New,
        quality: 100,
        short_dc: false,
        high_precision: false,
        planes: vec![plane(w, h), plane(cw, ch), plane(cw, ch)],
        precise: None,
        coefficients: None,
    };
    let n = 30;
    let t = std::time::Instant::now();
    let mut f = Frame::from_picture(&p);
    for _ in 1..n {
        f = Frame::from_picture(&p);
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0 / n as f64;
    eprintln!("4:2:0 → 4:2:2, 1080p: {ms:.2} ms a picture");
    // Each chroma row twice.
    assert_eq!(f.cb().len(), cw * h);
    assert_eq!(&f.cb()[..cw], &f.cb()[cw..2 * cw]);
    assert_eq!(&f.cb()[..cw], &p.planes[1].data[..cw]);
}

/// A picture whose planes have their sizes and no samples (one kept on a GPU that is
/// gone, taken as a memory picture) comes out black with every sample, not as a frame
/// with empty planes that the CPU compositor would slice.
#[test]
fn a_picture_without_samples_comes_out_black() {
    let (w, h) = (64usize, 36usize);
    for (fourcc, ch) in [(Fourcc::Shq2, h), (Fourcc::Shq0, h / 2)] {
        let sized = |pw: usize, ph: usize| Plane {
            width: pw,
            height: ph,
            data: Vec::new(),
        };
        let p = Picture {
            fourcc,
            width: w,
            height: h,
            format: idn_open_protocol::shq::Format::New,
            quality: 100,
            short_dc: false,
            high_precision: false,
            planes: vec![sized(w, h), sized(w / 2, ch), sized(w / 2, ch)],
            precise: None,
            coefficients: None,
        };
        for keep_420 in [false, true] {
            let f = Frame::from_owned_as(p.clone(), keep_420);
            assert!(f.has_samples(), "{fourcc:?} {keep_420}");
            assert_eq!(f, Frame::black(w, h), "{fourcc:?} {keep_420}");
        }
    }
}

/// A 4:2:0 picture made 4:2:2 keeps its luma where it is, not copied, and has each row of its
/// chroma twice; an odd height too.
#[test]
fn a_half_chroma_picture_keeps_its_luma() {
    let (w, h) = (64usize, 35usize);
    let (cw, ch) = (w / 2, h.div_ceil(2));
    let plane = |width: usize, height: usize| Plane {
        width,
        height,
        data: (0..width * height).map(|i| (i / width) as u8).collect(),
    };
    let p = Picture {
        fourcc: Fourcc::Shq0,
        width: w,
        height: h,
        format: idn_open_protocol::shq::Format::New,
        quality: 100,
        short_dc: false,
        high_precision: false,
        planes: vec![plane(w, h), plane(cw, ch), plane(cw, ch)],
        precise: None,
        coefficients: None,
    };
    let (copied, luma) = (Frame::from_picture(&p), p.planes[0].data.as_ptr());
    let f = Frame::from_owned(p);
    assert_eq!(f.y().as_ptr(), luma);
    assert_eq!(f, copied);
    assert!((0..h).all(|y| f.cb()[y * cw] as usize == y / 2));
}

/// A picture as a JPEG: well formed, smaller than its samples; odd sizes too.
#[test]
fn a_frame_makes_a_jpeg() {
    for (w, h) in [(320, 180), (321, 181)] {
        let mut f = Frame::solid(w, h, Ycc::from_rgb(200, 30, 30));
        let y = f.y_mut();
        for i in 0..y.len() / 2 {
            y[i] = 16 + (i % 200) as u8;
        }
        let j = f.jpeg(80);
        assert_eq!(&j[..2], &[0xff, 0xd8]);
        assert_eq!(&j[j.len() - 2..], &[0xff, 0xd9]);
        assert!(j.len() < w * h, "{} bytes", j.len());
    }
}

/// A preview's colours as a viewer shows them are the picture's (they came out of the wrong
/// matrix: 204, 34, 34 was shown as 188, 15, 36).
#[test]
fn a_jpeg_keeps_the_colours() {
    let (w, h) = (64, 36);
    for rgb in [[204u8, 34, 34], [34, 204, 34]] {
        for s in [Sampling::S422, Sampling::S420] {
            let f = Frame::solid_as(w, h, Ycc::from_rgb(rgb[0], rgb[1], rgb[2]), s);
            let j = f.jpeg(90);
            let mut d = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(&j));
            let shown = d.decode().unwrap();
            let mid = (h / 2 * w + w / 2) * 3;
            let px = &shown[mid..mid + 3];
            assert!(
                px.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 2),
                "{s:?}: {rgb:?} shown as {px:?}"
            );
        }
    }
}

#[test]
fn colours_go_both_ways() {
    for hex in ["#203060", "#ff0000", "#000000", "#ffffff", "#808080"] {
        let r = u8::from_str_radix(&hex[1..3], 16).unwrap();
        let g = u8::from_str_radix(&hex[3..5], 16).unwrap();
        let b = u8::from_str_radix(&hex[5..7], 16).unwrap();
        let back = Ycc::from_rgb(r, g, b).to_hex();
        // 8-bit limited range loses a little: within 2 per channel.
        let d = |i: usize| {
            (u8::from_str_radix(&back[i..i + 2], 16).unwrap() as i32
                - u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as i32)
                .abs()
        };
        assert!(
            d(1) <= 2 && d(3) <= 2 && d(5) <= 2,
            "{hex} came back {back}"
        );
    }
}

#[test]
fn fitting_letterboxes_and_keeps_colour() {
    let red = Ycc::from_rgb(255, 0, 0);
    let f = Frame::solid(640, 480, red).fitted(1920, 1080);
    assert_eq!((f.width, f.height), (1920, 1080));
    // 4:3 in 16:9: 1440 wide, centred; black bars left and right.
    assert_eq!(f.y()[540 * 1920 + 960], red.0);
    assert_eq!(f.y()[540 * 1920 + 100], 16);
    assert_eq!(f.cr()[540 * 960 + 480], red.2);
    assert_eq!(f.cr()[540 * 960 + 50], 128);
}

/// Where pictures go in the program: any whole sizes, an even column, never nothing.
#[test]
fn a_picture_fits_the_program() {
    for (from, into, want) in [
        ((640, 480), (1920, 1080), (240, 0, 1440, 1080)),
        // 719.65 rows; 607.5 columns; 607.5 rows; 267.75 rows; 37.4 columns.
        ((1366, 768), (1280, 720), (0, 0, 1280, 720)),
        ((1080, 1920), (1920, 1080), (656, 0, 608, 1080)),
        ((1920, 1080), (1080, 1920), (0, 656, 1080, 608)),
        ((1920, 1080), (476, 268), (0, 0, 476, 268)),
        ((100, 99), (64, 37), (12, 0, 37, 37)),
        // A third of a row: one.
        ((2000, 1), (640, 480), (0, 239, 640, 1)),
    ] {
        assert_eq!(
            Letterbox::fit(from.0, from.1, into.0, into.1, 1).rect(),
            want,
            "{from:?} in {into:?}"
        );
    }
}

#[test]
fn a_crop_scales_the_part() {
    // Left half white, right half black; the right half scaled up is all black.
    let mut f = Frame::black(64, 32);
    let y = f.y_mut();
    for row in 0..32 {
        for x in 0..32 {
            y[row * 64 + x] = 235;
        }
    }
    let right = f.scaled((0.5, 0.0, 1.0, 1.0), 64, 32);
    assert!(right.y()[8 * 64 + 4..8 * 64 + 60].iter().all(|&v| v == 16));
    let left = f.scaled((0.0, 0.0, 0.5, 1.0), 16, 8);
    assert!(left.y().iter().all(|&v| v == 235));
}

/// A picture decoded 4:2:0 (H.264, HEVC or codec/1 on the CPU: the library hands it
/// over as SHQ0 with planes of exactly its size, §S.2a) is kept 4:2:0 with no copy for
/// a 4:2:0 compositor, an odd height too; else written up to 4:2:2. Its chroma rows are
/// the ones it came with.
#[test]
fn a_decoded_420_picture_stays_420() {
    for (w, h) in [(8usize, 6usize), (6, 5)] {
        let (cw, ch) = (Frame::chroma_width(w), h.div_ceil(2));
        let plane = |pw: usize, ph: usize, base: u8| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph).map(|i| base.wrapping_add(i as u8)).collect(),
        };
        let decoded = || Picture {
            fourcc: Fourcc::Shq0,
            width: w,
            height: h,
            format: idn_open_protocol::shq::Format::New,
            quality: 0,
            short_dc: false,
            high_precision: false,
            planes: vec![plane(w, h, 16), plane(cw, ch, 60), plane(cw, ch, 160)],
            precise: None,
            coefficients: None,
        };
        let p = decoded();
        let at = p.planes[1].data.as_ptr();
        let kept = Frame::from_owned_as(p, true);
        assert_eq!(kept.sampling, Sampling::S420, "{w}x{h}");
        assert_eq!(kept.cb().as_ptr(), at, "{w}x{h}: no copy");
        assert_eq!(kept.cb().len(), cw * ch);
        let up = Frame::from_owned_as(decoded(), false);
        assert_eq!(up.sampling, Sampling::S422);
        assert_eq!(
            up.into_420().cb(),
            kept.cb(),
            "{w}x{h}: the same rows either way"
        );
        // Fitted for a 4:2:0 compositor at its own size: as it is.
        let fitted = kept.fitted_as(w, h, Sampling::S420);
        assert_eq!((fitted.sampling, fitted.cr()), (Sampling::S420, kept.cr()));
    }
}

/// A 6 × 5 picture whose chroma rows differ: row r holds 10 r + x (Cb), 200 − r (Cr).
fn rows_420_test(w: usize, h: usize) -> Frame {
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    let [_, cb, cr] = f.planes_mut();
    for r in 0..h {
        for x in 0..cw {
            cb[r * cw + x] = (10 * r + x) as u8;
            cr[r * cw + x] = (200 - r) as u8;
        }
    }
    f
}

/// Down to 4:2:0 (§S.2a): each pair of chroma rows averaged, rounded up as the
/// encoders' down step does; an odd height's last row alone; the luma kept.
#[test]
fn into_420_averages_row_pairs() {
    let (w, h) = (6, 5);
    let f = rows_420_test(w, h);
    let y = f.y().to_vec();
    let g = f.into_420();
    assert_eq!(g.sampling, Sampling::S420);
    assert_eq!(g.chroma_height(), 3);
    assert_eq!((g.cb().len(), g.cr().len()), (3 * 3, 3 * 3));
    assert_eq!(g.y(), &y[..]);
    // Rows 0 and 1: (x + 10 + x) / 2 rounded up = x + 5; rows 2 and 3: x + 25.
    assert_eq!(&g.cb()[..3], &[5, 6, 7]);
    assert_eq!(&g.cb()[3..6], &[25, 26, 27]);
    // Row 4 alone.
    assert_eq!(&g.cb()[6..], &[40, 41, 42]);
    // 200 and 199: 199.5 up to 200.
    assert_eq!(g.cr()[0], 200);
    // Already 4:2:0: as it is.
    assert_eq!(g.clone().into_420(), g);
}

/// Up to 4:2:2: each 4:2:0 chroma row written twice; down again it is the same
/// picture (a 4:2:0 picture loses nothing through the round trip).
#[test]
fn into_422_doubles_rows_and_round_trips() {
    let (w, h) = (6, 5);
    let small = rows_420_test(w, h).into_420();
    let big = small.clone().into_422();
    assert_eq!(big.sampling, Sampling::S422);
    assert_eq!(big.chroma_height(), h);
    let cw = 3;
    for r in 0..h {
        assert_eq!(
            &big.cb()[r * cw..][..cw],
            &small.cb()[(r / 2) * cw..][..cw],
            "row {r}"
        );
    }
    assert_eq!(big.clone().into_420(), small);
    // Already 4:2:2: as it is.
    assert_eq!(big.clone().into_422(), big);
    // The planes as sent: half the chroma rows.
    let planes = small.into_planes();
    assert_eq!((planes[1].width, planes[1].height), (cw, 3));
    assert_eq!(planes[2].data.len(), cw * 3);
}

/// A shared picture's planes made with one copy are the planes its copy gave
/// before (`clone`, to the chroma wanted, `into_planes`): 4:2:2 and 4:2:0 pictures,
/// odd and even heights, with alpha, to each chroma and to their own; the picture is
/// left as it was. Pictures without their samples here are left to the caller.
#[test]
fn planes_copied_are_the_planes_of_a_copy() {
    for (w, h) in [(6, 5), (8, 4), (2, 1)] {
        let mut keyed = rows_420_test(w, h);
        keyed.a = Some((0..w * h).map(|i| i as u8).collect());
        let pictures = [
            rows_420_test(w, h),
            rows_420_test(w, h).into_420(),
            keyed.clone(),
            keyed.into_420(),
        ];
        for f in &pictures {
            let before = f.clone();
            for want in [None, Some(Sampling::S422), Some(Sampling::S420)] {
                let old = match want {
                    None => f.clone().into_planes(),
                    Some(s) => f.clone().into_sampling(s).into_planes(),
                };
                let new = f.planes_copied(want).expect("has samples");
                assert_eq!(new, old, "{w}x{h} {:?} to {want:?}", f.sampling);
            }
            assert_eq!(f.y(), before.y());
            assert_eq!(
                (f.cb(), f.cr(), &f.a),
                (before.cb(), before.cr(), &before.a)
            );
        }
    }
    // Sizes only (no samples here): none.
    let mut sizes = Frame::black(4, 2);
    sizes.clear_planes(4, 2, Sampling::S422);
    assert_eq!(sizes.planes_copied(None), None);
    assert_eq!(sizes.planes_shared(None), None);
    // Too few chroma samples for its layout: none (the copy's way decides).
    let mut short = Frame::black(4, 4);
    let (y, cr) = (short.y().to_vec(), short.cr().to_vec());
    short.set_planes(y, vec![128; 3], cr);
    assert_eq!(short.planes_copied(Some(Sampling::S420)), None);
    assert_eq!(short.planes_shared(None), None);
}

/// The planes an output was sent before the code review, made as the old code made them (kept
/// here to hold the new ways to it): the frame's planes copied (`clone`), taken to
/// `want` (`into_420` averaging row pairs up, `into_422` writing each row twice; left
/// as they are with too few chroma samples), then `into_planes` (sizes from the
/// frame's, the alpha dropped).
fn old_planes(f: &Frame, want: Option<Sampling>) -> Vec<Plane> {
    let (w, h) = (f.width, f.height);
    let cw = Frame::chroma_width(w);
    let want = want.unwrap_or(f.sampling);
    let (mut cb, mut cr) = (f.cb().to_vec(), f.cr().to_vec());
    let half = h.div_ceil(2);
    match (f.sampling, want) {
        (Sampling::S422, Sampling::S420)
            if cw > 0 && h > 0 && cb.len() >= cw * h && cr.len() >= cw * h =>
        {
            let down = |c: &[u8]| -> Vec<u8> {
                let mut out = Vec::new();
                for j in 0..half {
                    let (r0, r1) = (2 * j, (2 * j + 1).min(h - 1));
                    for x in 0..cw {
                        out.push(mean_up(c[r0 * cw + x], c[r1 * cw + x]));
                    }
                }
                out
            };
            (cb, cr) = (down(&cb), down(&cr));
        }
        (Sampling::S420, Sampling::S422)
            if cw > 0 && h > 0 && cb.len() >= cw * half && cr.len() >= cw * half =>
        {
            let up = |c: &[u8]| -> Vec<u8> {
                (0..h)
                    .flat_map(|r| c[(r / 2) * cw..][..cw].iter().copied())
                    .collect()
            };
            (cb, cr) = (up(&cb), up(&cr));
        }
        _ => {}
    }
    let ch = want.chroma_height(h);
    vec![
        Plane {
            width: w,
            height: h,
            data: f.y().to_vec(),
        },
        Plane {
            width: cw,
            height: ch,
            data: cb,
        },
        Plane {
            width: cw,
            height: ch,
            data: cr,
        },
    ]
}

/// The planes each output sends now are the old copy's, byte for byte: shared as
/// they are where the picture is laid out as wanted (program, mixes, preview passed
/// through), else converted once ([`Frame::planes_copied`]), and a composed frame's
/// moved ([`Frame::into_planes`]); 4:2:2 and 4:2:0, odd and even sizes, with alpha.
#[test]
fn sent_planes_are_the_old_copys() {
    for (w, h) in [(6, 5), (8, 4), (2, 1), (64, 35), (66, 36)] {
        let mut keyed = varied(w, h, 3, false);
        keyed.a = Some((0..w * h).map(|i| (i * 7) as u8).collect());
        let pictures = [
            varied(w, h, 1, false),
            varied(w, h, 2, true).into_420(),
            rows_420_test(w, h),
            keyed.clone(),
            keyed.into_420(),
        ];
        for f in &pictures {
            for want in [None, Some(Sampling::S422), Some(Sampling::S420)] {
                let old = old_planes(f, want);
                let at = format!("{w}x{h} {:?} to {want:?}", f.sampling);
                let shared = f.planes_shared(want);
                let as_is = want.is_none_or(|s| s == f.sampling);
                assert_eq!(shared.is_some(), as_is, "{at}: shared only as it is");
                let new = shared
                    .map(|p| (*p).clone())
                    .or_else(|| f.planes_copied(want))
                    .expect("has samples");
                assert_eq!(new, old, "{at}");
                let s = want.unwrap_or(f.sampling);
                assert_eq!(f.clone().into_sampling(s).into_planes(), old, "{at}: moved");
                assert_eq!(
                    *f.clone().into_sampling(s).into_shared_planes(),
                    old,
                    "{at}"
                );
            }
        }
    }
}

/// A picture passed through unchanged is sent with its own planes, the very
/// memory it was decoded into (no copy); a copy of it shares them until it is written
/// to, then has its own and the planes sent and the picture are left as they were.
#[test]
fn a_picture_passed_through_is_sent_with_its_own_planes() {
    for (fourcc, keep_420) in [(Fourcc::Shq2, false), (Fourcc::Shq0, true)] {
        let (w, h) = (64, 36);
        let ch = if keep_420 { h / 2 } else { h };
        let plane = |pw: usize, ph: usize, base: u8| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph).map(|i| base.wrapping_add(i as u8)).collect(),
        };
        let p = Picture {
            fourcc,
            width: w,
            height: h,
            format: idn_open_protocol::shq::Format::New,
            quality: 100,
            short_dc: false,
            high_precision: false,
            planes: vec![plane(w, h, 16), plane(w / 2, ch, 60), plane(w / 2, ch, 160)],
            precise: None,
            coefficients: None,
        };
        let at = [0, 1, 2].map(|k| p.planes[k].data.as_ptr());
        let f = Arc::new(Frame::from_owned_as(p, keep_420));
        let sent = f.planes_shared(None).expect("its samples are here");
        assert!(Arc::ptr_eq(&sent, &f.planes), "{fourcc:?}: its own set");
        for (k, at) in at.into_iter().enumerate() {
            assert_eq!(sent[k].data.as_ptr(), at, "{fourcc:?} plane {k}: no copy");
        }
        let again = f.planes_shared(Some(f.sampling)).expect("laid out so");
        assert!(Arc::ptr_eq(&again, &sent));
        let other = match f.sampling {
            Sampling::S422 => Sampling::S420,
            Sampling::S420 => Sampling::S422,
        };
        assert_eq!(
            f.planes_shared(Some(other)),
            None,
            "converted by the caller"
        );
        // A copy: shared, then its own once written to.
        let mut c = (*f).clone();
        assert!(Arc::ptr_eq(&c.planes, &sent));
        c.y_mut()[0] = 1;
        assert!(!Arc::ptr_eq(&c.planes, &sent));
        assert_eq!((sent[0].data[0], f.y()[0], c.y()[0]), (16, 16, 1));
        assert_eq!(c.y()[1..], f.y()[1..]);
        assert_eq!((c.cb(), c.cr()), (f.cb(), f.cr()));
        // A composed frame's planes handed over: moved, not copied.
        let mut composed = Frame::black(w, h);
        composed.y_mut()[0] = 30;
        let y_at = composed.y().as_ptr();
        let moved = composed.into_shared_planes();
        assert_eq!((moved[0].data.as_ptr(), moved[0].data[0]), (y_at, 30));
    }
}

/// A 4:2:0 picture fitted or scaled (the multiview's program tile) comes out 4:2:2: at
/// its own size exactly its 4:2:2 version; scaled, the luma the same and the chroma
/// (interpolated from its own rows) within a row pair's step of it.
#[test]
fn a_420_picture_fits_and_scales_as_422() {
    let (w, h) = (64, 36);
    let mut f = Frame::black(w, h);
    let cw = Frame::chroma_width(w);
    // A smooth slope, the same in each pair of rows (a 4:2:0 picture's 4:2:2 form).
    let cb = f.cb_mut();
    for r in 0..h {
        for x in 0..cw {
            cb[r * cw + x] = (16 + x * 3 + (r / 2) * 5) as u8;
        }
    }
    let small = f.clone().into_420();
    let same = small.fitted(w, h);
    assert_eq!(same.sampling, Sampling::S422);
    assert_eq!(same, f);
    let near = |a: &Frame, b: &Frame| {
        assert_eq!(a.sampling, Sampling::S422);
        assert_eq!(
            (a.width, a.height, a.cb().len()),
            (b.width, b.height, b.cb().len())
        );
        assert_eq!(a.y(), b.y());
        let d = a.cb().iter().zip(b.cb()).map(|(p, q)| p.abs_diff(*q)).max();
        assert!(d.unwrap_or(0) <= 5, "chroma off by {d:?}");
    };
    near(&small.fitted(32, 18), &f.fitted(32, 18));
    near(
        &small.scaled((0.25, 0.25, 0.75, 0.75), 32, 18),
        &f.scaled((0.25, 0.25, 0.75, 0.75), 32, 18),
    );
}

/// §S.2a: pasted into a 4:2:0 picture (at an odd row too, and clipped), the same as the
/// 4:2:2 paste averaged down; a 4:2:0 picture pasted into a 4:2:2 one, as its 4:2:2
/// form is; into a 4:2:0 one at an even row, its own rows copied.
#[test]
fn a_paste_in_420_is_the_422_one_averaged_down() {
    let (w, h) = (64, 35);
    let dst = varied(w, h, 1, false);
    let mut src = varied(30, 15, 2, false);
    // Rows that differ in a pair (a 4:2:2 picture of its own).
    let scw = Frame::chroma_width(30);
    for r in (1..15).step_by(2) {
        src.cb_mut()[r * scw..(r + 1) * scw]
            .iter_mut()
            .for_each(|v| *v = v.wrapping_add(9));
    }
    for (x, y) in [(0, 0), (10, 7), (40, 30), (2, 1)] {
        let mut want = dst.clone();
        want.paste(&src, x, y);
        let mut got = dst.clone().into_420();
        got.paste(&src, x, y);
        assert_eq!(got, want.into_420(), "at ({x}, {y})");
    }
    let small = varied(30, 15, 3, false).into_420();
    for (x, y) in [(4, 6), (10, 7)] {
        let mut want = dst.clone();
        want.paste(&small.clone().into_422(), x, y);
        let mut got = dst.clone();
        got.paste(&small, x, y);
        assert_eq!(got, want, "4:2:0 into 4:2:2 at ({x}, {y})");
        let mut got = dst.clone().into_420();
        got.paste(&small, x, y);
        assert_eq!(got, want.into_420(), "4:2:0 into 4:2:0 at ({x}, {y})");
    }
}

/// Fitted in 4:2:0 (§S.2a): at its own size, a picture converted; scaled, fitted at
/// 4:2:2 and averaged down (as the GPU makes a scaled layer).
#[test]
fn fitted_as_420() {
    let f = varied(64, 36, 4, false);
    let g = f.fitted_as(64, 36, Sampling::S420);
    assert_eq!(g, f.clone().into_420());
    assert_eq!(g.fitted_as(64, 36, Sampling::S420), g);
    assert_eq!(
        f.fitted_as(40, 30, Sampling::S420),
        f.fitted(40, 30).into_420()
    );
    assert_eq!(
        Frame::solid_as(8, 5, Ycc::BLACK, Sampling::S420),
        Frame::black(8, 5).into_420()
    );
}

/// SpeedHQ 4:2:0 coefficients reconstructed on the CPU (§S.2a): asked for 4:2:0, the
/// picture keeps its own chroma rows, as a whole decode gives them; asked for 4:2:2,
/// each of those rows twice (only pictures in memory were
/// tested).
#[test]
fn coefficients_in_420_come_out_with_their_own_rows() {
    use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
    use idn_open_protocol::shq::{Limits, VideoParams, decode, decode_coefficients};
    let (w, h) = (64, 32);
    let (cw, ch) = (Frame::chroma_width(w), h / 2);
    let plane = |width: usize, height: usize, step: usize| Plane {
        width,
        height,
        data: (0..width * height)
            .map(|i| (16 + (i * step) % 200) as u8)
            .collect(),
    };
    let planes = vec![plane(w, h, 7), plane(cw, ch, 3), plane(cw, ch, 5)];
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
    let whole = Frame::from_owned_as(decode(&vp, &payload, &Limits::default()).unwrap(), true);
    assert_eq!(whole.sampling, Sampling::S420);
    let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
    let f = Frame::from_owned(Picture::from_coefficients(c));
    assert!(f.deferred());
    let near = |a: &[u8], b: &[u8]| {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1)
    };
    let as_420 = f.pixels_as(Sampling::S420);
    assert_eq!(as_420.sampling, Sampling::S420);
    assert_eq!((as_420.cb().len(), as_420.cr().len()), (cw * ch, cw * ch));
    assert!(near(as_420.y(), whole.y()));
    assert!(near(as_420.cb(), whole.cb()));
    assert!(near(as_420.cr(), whole.cr()));
    let as_422 = f.pixels_as(Sampling::S422);
    assert_eq!(as_422.sampling, Sampling::S422);
    assert_eq!(as_422.y(), as_420.y());
    for (p422, p420) in [(as_422.cb(), as_420.cb()), (as_422.cr(), as_420.cr())] {
        assert_eq!(p422.len(), cw * h);
        for r in 0..h {
            assert_eq!(p422[r * cw..][..cw], p420[(r / 2) * cw..][..cw], "row {r}");
        }
    }
}

/// A picture's memory is counted as allocated, not as used (a small picture's planes
/// in a larger one's memory took several times what was counted, a lab check); made to
/// fit, it takes what it uses, its samples the same. A plane shared with a copy is left
/// as it is.
#[test]
fn memory_counted_as_allocated_and_made_to_fit() {
    let roomy = |n: usize, v: u8| {
        let mut d = Vec::with_capacity(4 * n);
        d.resize(n, v);
        d
    };
    let (w, h) = (64usize, 16usize);
    let n = w * h;
    let c = Frame::chroma_width(w) * h;
    let mut f = Frame::from_planes(
        w,
        h,
        Sampling::S422,
        roomy(n, 16),
        roomy(c, 128),
        roomy(c, 128),
    );
    let used = n + 2 * c;
    assert!(f.bytes() >= 4 * used, "{}", f.bytes());
    let copy = f.clone();
    f.fit_memory();
    assert!(f.bytes() >= 4 * used, "shared: left as it is");
    drop(copy);
    f.fit_memory();
    assert!(f.bytes() <= used * 5 / 4, "{} for {used}", f.bytes());
    assert_eq!((f.y().len(), f.cb().len(), f.cr().len()), (n, c, c));
    assert!(f.y().iter().all(|&v| v == 16) && f.cb().iter().all(|&v| v == 128));
    // One with no more room than a quarter over is left as it is.
    let mut g = Frame::solid(w, h, Ycc::BLACK);
    let before = g.bytes();
    g.fit_memory();
    assert_eq!(g.bytes(), before);
}

/// How long a picture that was read from the GPU takes to go up there again is noted on the thread
/// it goes up on, each time and all its parts; what goes up of it is its samples, with the 16 bits
/// it is kept with. Of others nothing is noted.
#[cfg(feature = "gpu")]
#[test]
fn what_goes_up_again_is_measured() {
    let ms = std::time::Duration::from_millis;
    let plain = Frame::solid(32, 16, Ycc::WHITE);
    let mut f = Frame::solid(32, 16, Ycc::WHITE).into_brought();
    assert!(f.to_go_up() && !plain.to_go_up() && !f.clone().to_go_up());
    plain.went_up(ms(9));
    assert_eq!(Frame::gone_up(), ms(0));
    f.went_up(ms(3));
    f.went_up(ms(2));
    assert_eq!(Frame::gone_up(), ms(5));
    // (For another input, some seconds later: the whole of it again.)
    assert!(f.to_go_up());
    f.went_up(ms(4));
    assert_eq!(Frame::gone_up(), ms(4));
    assert_eq!(f.up_bytes(), 2 * 32 * 16);
    f.original = Some(Arc::new(Original {
        color: ColorConfig::default(),
        samples: Samples::Here([vec![0; 32 * 16], vec![0; 16 * 16], vec![0; 16 * 16]]),
    }));
    assert_eq!(f.up_bytes(), 3 * 2 * 32 * 16);
}

/// A picture that can't be read back from the GPU is the last one of its source that was,
/// at the size and in the chroma asked for (black before the first), and the error is there
/// for the state.
#[cfg(feature = "gpu")]
#[test]
fn a_failed_read_from_the_gpu_keeps_the_last_picture() {
    let reads = ReadBack::default();
    let (w, h) = (64usize, 36usize);
    assert_eq!(reads.error(), None);
    let failed = |size, keep_420| reads.failed("device lost".into(), size, keep_420);
    assert_eq!(failed((w, h), false), Frame::black(w, h));
    assert_eq!(reads.error().as_deref(), Some("device lost"));
    let pic = varied(w, h, 3, false);
    assert_eq!(reads.read(pic.clone()), pic);
    // A tile's smaller copy read just after doesn't take its place.
    reads.read(varied(w / 2, h / 2, 5, false));
    assert_eq!(failed((w, h), false), pic);
    let small = failed((w / 2, h / 2), false);
    assert_eq!((small.width, small.height), (w / 2, h / 2));
    assert_ne!(small, Frame::black(w / 2, h / 2));
    // Kept in 4:2:0: handed out so only where that is asked for.
    let pic = varied(w, h, 7, false).into_420();
    reads.read(pic.clone());
    assert_eq!(failed((w, h), true), pic);
    assert_eq!(failed((w, h), false), pic.into_422());
}
