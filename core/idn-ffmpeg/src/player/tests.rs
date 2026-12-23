use super::*;

/// Quarter turns: exact on a small plane, four of them the identity, and 4:2:2 and
/// 4:2:0 shapes after a quarter turn (checked against FFmpeg's own turned decode by
/// hand).
#[test]
fn pictures_turn_as_their_display_matrix_says() {
    use idn_open_protocol::shq::Plane;
    let p = Plane {
        width: 3,
        height: 2,
        data: vec![1, 2, 3, 4, 5, 6],
    };
    // 1 2 3      counter-clockwise:  3 6
    // 4 5 6                          2 5
    //                                1 4
    assert_eq!(turn(&p, 1).data, [3, 6, 2, 5, 1, 4]);
    assert_eq!(turn(&p, 3).data, [4, 1, 5, 2, 6, 3]);
    assert_eq!(turn(&p, 2).data, [6, 5, 4, 3, 2, 1]);
    let big = Plane {
        width: 37,
        height: 70,
        data: (0..37 * 70).map(|i| (i * 7) as u8).collect(),
    };
    let mut t = turn(&big, 1);
    for _ in 0..3 {
        t = turn(&t, 1);
    }
    assert_eq!(t, big);
    let pf = PlanarFrame {
        layout: Fourcc::Shq2,
        width: 37,
        height: 20,
        planes: Arc::new(vec![
            Plane {
                width: 37,
                height: 20,
                data: vec![16; 37 * 20],
            },
            Plane {
                width: 19,
                height: 20,
                data: vec![128; 19 * 20],
            },
            Plane {
                width: 19,
                height: 20,
                data: vec![128; 19 * 20],
            },
        ]),
        timestamp: None,
        timecode: None,
        audio: None,
        coded: None,
    };
    let r = rotated(pf, 270);
    assert_eq!((r.width, r.height), (20, 37));
    let shapes: Vec<_> = r
        .planes
        .iter()
        .map(|p| (p.width, p.height, p.data.len()))
        .collect();
    assert_eq!(shapes, [(20, 37, 740), (10, 37, 370), (10, 37, 370)]);
    // 4:2:0, odd both ways: 37x21 (chroma 19x11) turned is 21x37 (chroma 11x19).
    let plane = |w: usize, h: usize| Plane {
        width: w,
        height: h,
        data: (0..w * h).map(|i| i as u8).collect(),
    };
    let pf = PlanarFrame {
        layout: Fourcc::Shq0,
        width: 37,
        height: 21,
        planes: Arc::new(vec![plane(37, 21), plane(19, 11), plane(19, 11)]),
        timestamp: None,
        timecode: None,
        audio: None,
        coded: None,
    };
    let r = rotated(pf, 90);
    assert_eq!((r.layout, r.width, r.height), (Fourcc::Shq0, 21, 37));
    let shapes: Vec<_> = r.planes.iter().map(|p| (p.width, p.height)).collect();
    assert_eq!(shapes, [(21, 37), (11, 19), (11, 19)]);
    assert_eq!(r.planes[1], turn(&plane(19, 11), 1));
    // With alpha (SHQ7: 4:2:2 and a full-size alpha plane): the alpha turns as luma
    // does, the four planes kept (three, every picture refused).
    let pf = PlanarFrame {
        layout: Fourcc::Shq7,
        width: 37,
        height: 20,
        planes: Arc::new(vec![
            plane(37, 20),
            plane(19, 20),
            plane(19, 20),
            plane(37, 20),
        ]),
        timestamp: None,
        timecode: None,
        audio: None,
        coded: None,
    };
    let r = rotated(pf, 90);
    assert_eq!((r.layout, r.width, r.height), (Fourcc::Shq7, 20, 37));
    assert_eq!(r.planes.len(), Fourcc::Shq7.plane_sizes(20, 37).len());
    assert_eq!(r.planes[3], turn(&plane(37, 20), 1));
    // 4:4:4 (SHQ4, SHQ9): every plane turns as luma does, the chroma kept full size
    // (halved as 4:2:2's).
    for (layout, n) in [(Fourcc::Shq4, 3), (Fourcc::Shq9, 4)] {
        let pf = PlanarFrame {
            layout,
            width: 37,
            height: 20,
            planes: Arc::new((0..n).map(|_| plane(37, 20)).collect()),
            timestamp: None,
            timecode: None,
            audio: None,
            coded: None,
        };
        let r = rotated(pf, 90);
        assert_eq!(r.planes.len(), layout.plane_sizes(20, 37).len());
        for (p, (w, h)) in r.planes.iter().zip(layout.plane_sizes(20, 37)) {
            assert_eq!(*p, turn(&plane(37, 20), 1), "{layout:?}");
            assert_eq!((p.width, p.height), (w, h), "{layout:?}");
        }
    }
}

/// A captured screen goes out opaque whatever its pixel format says: Windows gives
/// BGRA, which went out as SHQ7 with the desktop's fourth byte as alpha (owner
/// 2026-12-10). The same picture not from a screen keeps its alpha.
#[test]
fn a_screens_bgra_goes_out_opaque() {
    let (w, h) = (8usize, 4usize);
    let f = Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_BGRA).unwrap();
    let (p, stride) = f.plane(0);
    for y in 0..h {
        for x in 0..w {
            // SAFETY: the frame's own plane, `stride` × `h` bytes, 4 bytes a pixel.
            unsafe {
                let px = p.add(y * stride + 4 * x);
                *px = 10;
                *px.add(1) = 200;
                *px.add(2) = 30;
                *px.add(3) = 7;
            }
        }
    }
    let (mut scaler, mut scaled) = (None, None);
    let screen = screen_to_planar(FrameRef(f.0), &mut scaler, &mut scaled).unwrap();
    assert_eq!(screen.layout, Fourcc::Shq2);
    assert_eq!(screen.planes.len(), 3);
    let other = to_planar(FrameRef(f.0), &mut scaler, &mut scaled, None).unwrap();
    assert_eq!(other.layout, Fourcc::Shq7);
    // The same picture apart from the alpha plane.
    assert_eq!(screen.planes[..3], other.planes[..3]);
}

/// Above 1080p, 4:2:0 pictures go out 4:2:0 as NDI's senders send them, the same
/// samples swscale gives (NV12 and I420 straight, P010 through swscale); 1080p and
/// 4:2:2 sources stay 4:2:2.
#[test]
fn big_420_pictures_go_out_420() {
    use ff::AVPixelFormat::*;
    // A picture of `fmt` with every byte of every plane set from its position.
    let picture = |w: usize, h: usize, fmt| {
        let f = Frame::alloc(w, h, fmt).unwrap();
        for i in 0..3 {
            let (p, stride) = f.plane(i);
            if p.is_null() {
                break;
            }
            let rows = if i == 0 || fmt == AV_PIX_FMT_YUV422P {
                h
            } else {
                h.div_ceil(2)
            };
            for r in 0..rows {
                for x in 0..stride {
                    // SAFETY: inside plane i: `rows` rows of `stride` bytes, as allocated.
                    unsafe { *p.add(r * stride + x) = (x * 7 + r * 3 + i * 50) as u8 };
                }
            }
        }
        f
    };
    for (w, h, fmt, layout) in [
        (3840, 2160, AV_PIX_FMT_NV12, Fourcc::Shq0),
        (2562, 1442, AV_PIX_FMT_NV12, Fourcc::Shq0),
        (3840, 2160, AV_PIX_FMT_YUV420P, Fourcc::Shq0),
        (3840, 2160, AV_PIX_FMT_P010LE, Fourcc::Shq0),
        (1920, 1080, AV_PIX_FMT_NV12, Fourcc::Shq2),
        (3840, 2160, AV_PIX_FMT_YUV422P, Fourcc::Shq2),
    ] {
        let src = picture(w, h, fmt);
        let (mut sc, mut sd) = (None, None);
        let p = to_planar(src.as_ref(), &mut sc, &mut sd, None).unwrap();
        assert_eq!(p.layout, layout, "{fmt:?} {w}x{h}");
        let ch = if layout == Fourcc::Shq0 {
            h.div_ceil(2)
        } else {
            h
        };
        let shapes: Vec<_> = p.planes.iter().map(|q| (q.width, q.height)).collect();
        assert_eq!(shapes, [(w, h), (w.div_ceil(2), ch), (w.div_ceil(2), ch)]);
        // The direct conversions against swscale's I420: 8-bit the same, P010 at most a
        // step apart (rounded here; swscale's own rounding differs).
        if layout == Fourcc::Shq0 {
            let dst = Frame::alloc(w, h, AV_PIX_FMT_YUV420P).unwrap();
            Scaler::run(&mut None, src.as_ref(), &dst).unwrap();
            let want = [
                dst.to_plane(0, w, h),
                dst.to_plane(1, w.div_ceil(2), ch),
                dst.to_plane(2, w.div_ceil(2), ch),
            ];
            let step = if fmt == AV_PIX_FMT_P010LE { 1 } else { 0 };
            for (got, want) in p.planes.iter().zip(&want) {
                let worst = got.data.iter().zip(&want.data).map(|(a, b)| a.abs_diff(*b));
                assert!(worst.max().unwrap() <= step, "{fmt:?} {w}x{h}");
            }
        }
    }
}

/// Turning a 2160p picture (cargo test --release -p idn-ffmpeg --lib turn_speed -- --ignored --nocapture).
#[test]
#[ignore = "timing"]
fn turn_speed() {
    use idn_open_protocol::shq::Plane;
    let (w, h) = (3840usize, 2160usize);
    let pl = |pw: usize| Plane {
        width: pw,
        height: h,
        data: (0..pw * h).map(|i| i as u8).collect(),
    };
    let pf = PlanarFrame {
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        planes: Arc::new(vec![pl(w), pl(w / 2), pl(w / 2)]),
        timestamp: None,
        timecode: None,
        audio: None,
        coded: None,
    };
    for q in [90u16, 180] {
        let t = Instant::now();
        for _ in 0..5 {
            std::hint::black_box(rotated(pf.clone(), q));
        }
        println!(
            "turning 2160p by {q}: {:.2} ms",
            t.elapsed().as_secs_f64() * 200.0
        );
    }
}

/// Picture files made by the ffmpeg program (skipped without it): BT.709 limited
/// range out, alpha kept.
#[test]
fn stills_are_bt709_with_their_alpha() {
    let dir = idn_common::testing::TempDir::new("still");
    let make = |name: &str, colour: &str, fmt: &str| {
        let out = dir.join(name);
        let ok = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("color=c={colour}:s=32x16,format={fmt}"))
            .args(["-frames:v", "1"])
            .arg(&out)
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(out)
    };
    let Some(red) = make("red.png", "0xFD0000", "rgb24") else {
        idn_common::testing::skip("ffmpeg", "no ffmpeg program");
        return;
    };
    let at = |p: &PlanarFrame| {
        (
            p.planes[0].data[40],
            p.planes[1].data[20],
            p.planes[2].data[20],
        )
    };
    let near = |got: (u8, u8, u8), want: (u8, u8, u8)| {
        [(got.0, want.0), (got.1, want.1), (got.2, want.2)]
            .iter()
            .all(|&(g, w)| g.abs_diff(w) <= 1)
    };
    for (file, want) in [
        (red, (62, 103, 239)),
        (
            make("lime.png", "0x00FD00", "rgb24").unwrap(),
            (171, 42, 27),
        ),
        (
            make("blue.png", "0x0000FE", "rgb24").unwrap(),
            (32, 240, 118),
        ),
        // JPEG: BT.601 full range in the file (4:4:4, and 4:2:0 as most are).
        (
            make("red.jpg", "0xFD0000", "yuvj444p").unwrap(),
            (62, 103, 239),
        ),
        (
            make("red420.jpg", "0xFD0000", "yuvj420p").unwrap(),
            (62, 103, 239),
        ),
    ] {
        let p = still(&file).unwrap();
        assert_eq!((p.layout, p.planes.len()), (Fourcc::Shq2, 3), "{file:?}");
        assert!(near(at(&p), want), "{file:?}: {:?}, want {want:?}", at(&p));
    }
    // As RGBA (a title's logo): the colour back, alpha kept or opaque.
    let near =
        |got: &[u8], want: [u8; 4], by: u8| got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= by);
    let red = make("red420.jpg", "0xFD0000", "yuvj420p").unwrap();
    let (w, h, px) = still_rgba(red).unwrap();
    assert_eq!(px.len(), w * h * 4);
    assert!(near(&px[..4], [253, 0, 0, 255], 3), "{:?}", &px[..4]);
    let (_, _, px) = still_rgba(make("bar.png", "0x2040C0BF", "rgba").unwrap()).unwrap();
    assert!(
        near(&px[..4], [0x20, 0x40, 0xC0, 0xBF], 2),
        "{:?}",
        &px[..4]
    );
    let p = still(make("bar.png", "0x2040C0BF", "rgba").unwrap()).unwrap();
    assert_eq!((p.layout, p.planes.len()), (Fourcc::Shq7, 4));
    assert!(
        p.planes[3].data.iter().all(|&a| a.abs_diff(191) <= 1),
        "{:?}",
        &p.planes[3].data[..4]
    );
}

/// A moving picture with alpha (ProRes 4444's 12-bit 4:4:4 and alpha) keeps it: SHQ7
/// (a stinger covered the whole picture).
#[test]
fn moving_pictures_keep_their_alpha() {
    let (w, h) = (64, 32);
    let src = Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_YUVA444P12LE).unwrap();
    // Mid grey, alpha 100 of 255 (12 bits: 100 × 16 + 8).
    for (k, v) in [(0, 2048u16), (1, 2048), (2, 2048), (3, 1608)] {
        let (p, stride) = src.plane(k);
        for r in 0..h {
            for x in 0..w {
                // SAFETY: inside plane k: w 16-bit samples in each of h rows.
                unsafe { *(p.add(r * stride) as *mut u16).add(x) = v };
            }
        }
    }
    let (mut sc, mut sd) = (None, None);
    let pf = to_planar(src.as_ref(), &mut sc, &mut sd, None).unwrap();
    assert_eq!((pf.layout, pf.planes.len()), (Fourcc::Shq7, 4));
    assert_eq!((pf.planes[3].width, pf.planes[3].height), (w, h));
    assert!(
        pf.planes[3].data.iter().all(|&a| a.abs_diff(100) <= 1),
        "{:?}",
        &pf.planes[3].data[..4]
    );
    assert_eq!(pf.planes[1].width, w / 2);
}

/// The conversion every decoded or captured picture goes through (a screen's BGR0 to
/// 4:2:2 planes; a file's NV12): BT.709 for RGB, and its time a picture.
///   cargo test --release -p idn-ffmpeg --lib -- --ignored --nocapture to_planar_time
#[test]
#[ignore = "timing"]
fn to_planar_time() {
    use ff::AVPixelFormat::*;
    for (fmt, name) in [
        (AV_PIX_FMT_BGR0, "BGR0 (screen)"),
        (AV_PIX_FMT_NV12, "NV12 (GPU decode)"),
        (AV_PIX_FMT_YUV420P, "I420 (software decode)"),
        (AV_PIX_FMT_P010LE, "P010 (10-bit GPU decode)"),
        (AV_PIX_FMT_YUYV422, "YUYV (webcam)"),
    ] {
        for (w, h) in [(1920, 1080), (3840, 2160)] {
            let src = Frame::alloc(w, h, fmt).unwrap();
            if fmt == AV_PIX_FMT_BGR0 {
                // Red, for the matrix.
                let (p, stride) = src.plane(0);
                for r in 0..h {
                    for x in 0..w {
                        // SAFETY: pixel x of row r of the BGR0 plane (4 bytes each).
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                [0u8, 0, 253, 0].as_ptr(),
                                p.add(r * stride + x * 4),
                                4,
                            )
                        };
                    }
                }
            }
            let (mut sc, mut sd) = (None, None);
            let p = to_planar(src.as_ref(), &mut sc, &mut sd, None).unwrap();
            if fmt == AV_PIX_FMT_BGR0 {
                let got = (
                    p.planes[0].data[0],
                    p.planes[1].data[0],
                    p.planes[2].data[0],
                );
                assert!(
                    got.0.abs_diff(62) <= 1 && got.1.abs_diff(103) <= 1 && got.2.abs_diff(239) <= 1,
                    "{got:?}"
                );
            }
            // The process's CPU time (this test runs alone), not only the wall time:
            // the library's converter uses every core.
            let cpu = || {
                let s = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
                // After the name: state, …, utime and stime (fields 14 and 15).
                let f: Vec<&str> = s
                    .rsplit(')')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .collect();
                let n = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
                (n(11) + n(12)) * 10.0
            };
            let n = 60;
            let (t, c) = (Instant::now(), cpu());
            for _ in 0..n {
                to_planar(src.as_ref(), &mut sc, &mut sd, None).unwrap();
            }
            println!(
                "{name} {w}x{h}: {:.2} ms a picture, {:.2} ms of CPU",
                t.elapsed().as_secs_f64() * 1e3 / n as f64,
                (cpu() - c) / n as f64
            );
        }
    }
}

#[test]
fn mp4_configuration_and_nal_units_become_annex_b() {
    // avcC: version 1, profile/compat/level, length size 4, one SPS, one PPS.
    let avcc = [
        1, 0x64, 0, 0x28, 0xff, 0xe1, 0, 3, 0x67, 1, 2, 1, 0, 2, 0x68, 9,
    ];
    let (len, params) = parse_config(Codec::H264, &avcc).unwrap();
    assert_eq!(len, Some(4));
    assert_eq!(params, [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 9]);
    let au = [0, 0, 0, 2, 0x65, 7, 0, 0, 0, 1, 0x06];
    assert_eq!(
        to_annex_b(&au, Some(4)).unwrap(),
        [0, 0, 0, 1, 0x65, 7, 0, 0, 0, 1, 0x06]
    );
    assert_eq!(to_annex_b(&au[..5], Some(4)), None, "truncated");
    assert_eq!(
        parse_config(Codec::H264, &[0, 0, 0, 1, 0x67]).unwrap().0,
        None
    );
}

/// A file's description comes from its real pixel format and colours: BT.601 however it is
/// named, 10 bits for a 10-bit HDR file, and what the container leaves out from the first
/// decoded picture; RGB (converted here) stays BT.709 in 8 bits.
#[test]
fn a_file_is_described_as_its_pictures_are() {
    use ff::AVColorPrimaries as P;
    use ff::AVColorSpace as S;
    use ff::AVColorTransferCharacteristic as T;
    use ff::AVPixelFormat as F;
    use idn_open_protocol::color::{ColorConfig, Matrix, Primaries, Transfer};
    let of = |d: &Description| {
        let mut c = ColorConfig::default();
        let bits = describe(d, &mut c);
        (c.matrix, c.transfer, c.primaries, bits)
    };
    let unsaid = Description {
        format: F::AV_PIX_FMT_YUV420P,
        space: S::AVCOL_SPC_UNSPECIFIED,
        trc: T::AVCOL_TRC_UNSPECIFIED,
        primaries: P::AVCOL_PRI_UNSPECIFIED,
        height: 1080,
    };
    let sdr = |m: Matrix| (m, Transfer::Sdr, Primaries::Bt709, 8);
    assert_eq!(of(&unsaid), sdr(Matrix::Bt709));
    let sd = Description {
        height: 480,
        ..unsaid
    };
    assert_eq!(of(&sd), sdr(Matrix::Bt601));
    for space in [
        S::AVCOL_SPC_BT470BG,
        S::AVCOL_SPC_SMPTE170M,
        S::AVCOL_SPC_SMPTE240M,
    ] {
        assert_eq!(of(&Description { space, ..unsaid }), sdr(Matrix::Bt601));
    }
    let hdr = Description {
        format: F::AV_PIX_FMT_YUV420P10LE,
        space: S::AVCOL_SPC_BT2020_NCL,
        trc: T::AVCOL_TRC_SMPTE2084,
        primaries: P::AVCOL_PRI_BT2020,
        height: 2160,
    };
    let hdr_is = (Matrix::Bt2020, Transfer::Pq, Primaries::Bt2020, 10);
    assert_eq!(of(&hdr), hdr_is);
    let rgb = Description {
        format: F::AV_PIX_FMT_BGR24,
        ..sd
    };
    assert_eq!(of(&rgb), sdr(Matrix::Bt709));
    // The container says nothing: the picture's own, and the other way round.
    let nothing = Description {
        format: F::AV_PIX_FMT_NONE,
        ..unsaid
    };
    assert_eq!(of(&nothing), sdr(Matrix::Bt709));
    assert_eq!(of(&or_stream(hdr, &nothing)), hdr_is);
    assert_eq!(of(&or_stream(nothing, &hdr)), hdr_is);
}
