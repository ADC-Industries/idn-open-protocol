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
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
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
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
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
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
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
            own_clock: false,
            audio: None,
            coded: None,
            color: None,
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
        own_clock: false,
        audio: None,
        coded: None,
        color: None,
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
        describe(d, &mut c);
        (c.matrix, c.transfer, c.primaries, sent_bits(d.format, true))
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

/// The bits a file's pictures go out with: its own 8, 10 for 10 and more, and 8 with the
/// setting off, with alpha and from RGB.
#[test]
fn each_file_goes_out_in_its_own_bits() {
    use ff::AVPixelFormat::*;
    for (format, bits) in [
        (AV_PIX_FMT_YUV420P, 8),
        (AV_PIX_FMT_NV12, 8),
        (AV_PIX_FMT_YUVJ420P, 8),
        (AV_PIX_FMT_YUV420P9LE, 8),
        (AV_PIX_FMT_YUV420P10LE, 10),
        (AV_PIX_FMT_P010LE, 10),
        (AV_PIX_FMT_YUV422P10LE, 10),
        (AV_PIX_FMT_YUV444P10LE, 10),
        (AV_PIX_FMT_YUV422P12LE, 10),
        (AV_PIX_FMT_YUV444P12LE, 10),
        (AV_PIX_FMT_YUVA444P10LE, 8),
        (AV_PIX_FMT_YUVA444P12LE, 8),
        (AV_PIX_FMT_GBRP10LE, 8),
        (AV_PIX_FMT_RGB48LE, 8),
        (AV_PIX_FMT_NONE, 8),
    ] {
        assert_eq!(sent_bits(format, true), bits, "{format:?}");
        assert_eq!(sent_bits(format, false), 8, "{format:?}, 10 bits off");
    }
}

/// A `w` × `h` picture of `format` (16-bit samples), each plane filled with its value.
fn deep_picture(w: usize, h: usize, format: ff::AVPixelFormat, values: &[u16]) -> Frame {
    use ff::AVPixelFormat::*;
    let f = Frame::alloc(w, h, format).unwrap();
    let ch = match format {
        AV_PIX_FMT_P010LE | AV_PIX_FMT_YUV420P10LE | AV_PIX_FMT_YUV420P12LE => h.div_ceil(2),
        _ => h,
    };
    let cw = match format {
        AV_PIX_FMT_YUV444P10LE | AV_PIX_FMT_YUVA444P10LE => w,
        _ => w.div_ceil(2),
    };
    let nv = format == AV_PIX_FMT_P010LE;
    let planes = if nv { 2 } else { values.len() };
    for i in 0..planes {
        let (p, stride) = f.plane(i);
        let (pw, ph) = match i {
            0 | 3 => (w, h),
            _ if nv => (2 * cw, ch),
            _ => (cw, ch),
        };
        for r in 0..ph {
            for x in 0..pw {
                let v = values[if nv && i == 1 { 1 + x % 2 } else { i }];
                // SAFETY: inside plane i: `pw` 16-bit samples in each of `ph` rows, as
                // allocated.
                unsafe { *(p.add(r * stride) as *mut u16).add(x) = v.to_le() };
            }
        }
    }
    f
}

/// Pictures above 8 bits go out in 16-bit samples, the layouts and plane sizes the 8-bit
/// ones have, with their rounding beside them; 8-bit pictures, and any with the setting
/// off, in 8 bits alone.
#[test]
fn deep_pictures_go_out_in_10_bits() {
    use ff::AVPixelFormat::*;
    let ten = Make {
        rotation: 0,
        ten_bit: true,
    };
    let (y, cb, cr) = (514u16, 301u16, 722u16);
    let low10 = [y, cb, cr];
    let high = low10.map(|v| v << 6);
    let low12 = low10.map(|v| v << 2);
    let mut sc = None;
    let mut sd = None;
    for (w, h, format, values, layout, exact) in [
        // Copied as they are: above 1080p 4:2:0, and 4:2:2 at any size, an odd one too.
        (2562, 1442, AV_PIX_FMT_P010LE, high, Fourcc::Shq0, true),
        (2561, 1441, AV_PIX_FMT_P010LE, high, Fourcc::Shq0, true),
        (
            2562,
            1442,
            AV_PIX_FMT_YUV420P10LE,
            low10,
            Fourcc::Shq0,
            true,
        ),
        (
            2562,
            1442,
            AV_PIX_FMT_YUV420P12LE,
            low12,
            Fourcc::Shq0,
            true,
        ),
        (64, 32, AV_PIX_FMT_YUV422P10LE, low10, Fourcc::Shq2, true),
        (37, 21, AV_PIX_FMT_YUV422P10LE, low10, Fourcc::Shq2, true),
        (64, 32, AV_PIX_FMT_YUV422P12LE, low12, Fourcc::Shq2, true),
        // Resampled to 4:2:2.
        (64, 32, AV_PIX_FMT_P010LE, high, Fourcc::Shq2, false),
        (64, 32, AV_PIX_FMT_YUV420P10LE, low10, Fourcc::Shq2, false),
        (64, 32, AV_PIX_FMT_YUV444P10LE, low10, Fourcc::Shq2, false),
    ] {
        let what = format!("{format:?} {w}x{h}");
        let src = deep_picture(w, h, format, &values);
        let s = ten
            .sent(src.as_ref(), &mut sc, &mut sd, None, false)
            .unwrap();
        let f = &s.frame;
        assert_eq!((f.layout, f.width, f.height), (layout, w, h), "{what}");
        let p = s.precise.as_ref().expect("16-bit planes");
        let sizes = layout.plane_sizes(w, h);
        assert_eq!((p.len(), f.planes.len()), (3, 3), "{what}");
        for (((p, q), size), v) in p.iter().zip(&*f.planes).zip(&sizes).zip(low10) {
            assert_eq!((p.width, p.height), *size, "{what}");
            assert_eq!((q.width, q.height), *size, "{what}: the frame's");
            assert_eq!(p.data.len(), size.0 * size.1, "{what}");
            assert!(q.data.is_empty(), "{what}: 8 bits made for nobody");
            let step = if exact { 0 } else { 64 };
            assert!(
                p.data.iter().all(|&x| x.abs_diff(v << 6) <= step),
                "{what}: {} for {}",
                p.data[0],
                v << 6
            );
        }
        // The setting off: in 8 bits, the layout the same.
        let off = Make {
            ten_bit: false,
            ..ten
        };
        let s = off
            .sent(src.as_ref(), &mut sc, &mut sd, None, false)
            .unwrap();
        assert!(s.precise.is_none(), "{what}, 10 bits off");
        assert_eq!(s.frame.layout, layout, "{what}, 10 bits off");
    }
    let eight = Frame::alloc(64, 32, AV_PIX_FMT_NV12).unwrap();
    let s = ten.sent(eight.as_ref(), &mut sc, &mut sd, None, false);
    assert!(s.unwrap().precise.is_none(), "an 8-bit picture");
    // With alpha: SHQ7 in 8 bits, its four planes kept.
    let keyed = deep_picture(64, 32, AV_PIX_FMT_YUVA444P10LE, &[y, cb, cr, 400]);
    let s = ten
        .sent(keyed.as_ref(), &mut sc, &mut sd, None, false)
        .unwrap();
    assert_eq!((s.frame.layout, s.frame.planes.len()), (Fourcc::Shq7, 4));
    assert!(s.precise.is_none(), "a picture with alpha");
}

/// An 8-bit picture of a stream or a camera is made as it always was, 10 bits wanted or not:
/// the same layout and samples, at each layout sent.
#[test]
fn an_8_bit_picture_is_made_as_before() {
    use ff::AVPixelFormat::*;
    for (w, h, format) in [
        (64usize, 32usize, AV_PIX_FMT_NV12),
        (64, 32, AV_PIX_FMT_YUV420P),
        (64, 32, AV_PIX_FMT_YUV422P),
        (2562, 1442, AV_PIX_FMT_YUV420P),
    ] {
        let what = format!("{format:?} {w}x{h}");
        let src = Frame::alloc(w, h, format).unwrap();
        let ch = if format == AV_PIX_FMT_YUV422P {
            h
        } else {
            h / 2
        };
        let planes = match format {
            AV_PIX_FMT_NV12 => vec![(w, h), (w, ch)],
            _ => vec![(w, h), (w / 2, ch), (w / 2, ch)],
        };
        for (i, (pw, ph)) in planes.into_iter().enumerate() {
            let (p, stride) = src.plane(i);
            for r in 0..ph {
                for x in 0..pw {
                    // SAFETY: inside plane i: `pw` bytes in each of `ph` rows, as allocated.
                    unsafe { *p.add(r * stride + x) = (16 + (r * 3 + x + i * 50) % 200) as u8 };
                }
            }
        }
        let was = to_planar(src.as_ref(), &mut None, &mut None, None).unwrap();
        for ten_bit in [true, false] {
            let make = Make {
                rotation: 0,
                ten_bit,
            };
            let s = make
                .sent(src.as_ref(), &mut None, &mut None, None, false)
                .unwrap();
            assert!(s.precise.is_none(), "{what}");
            let now = s.frame;
            assert_eq!(
                (now.layout, now.width, now.height),
                (was.layout, was.width, was.height),
                "{what}"
            );
            assert!(now.planes == was.planes, "{what}: other samples");
        }
    }
}

/// What a live source's output says of its bits: 10 of a 10-bit picture and 8 again of an
/// 8-bit one after it, 8 of both with the setting off, and what the application said where
/// it described the output itself.
#[test]
fn a_live_source_says_its_pictures_bits() {
    use idn_open_protocol::api::PublisherConfig;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let ten = deep_picture(64, 32, ff::AVPixelFormat::AV_PIX_FMT_P010LE, &[514 << 6; 3]);
    let eight = Frame::alloc(64, 32, ff::AVPixelFormat::AV_PIX_FMT_NV12).unwrap();
    for (ten_bit, want) in [
        (Some(true), [10, 8, 10]),
        (Some(false), [8, 8, 8]),
        (None, [12, 12, 12]),
    ] {
        let out = Output::new(&publisher, OutputConfig::new("Live")).unwrap();
        out.set_bits(12);
        let mut said = Said::new(ten_bit);
        let got = [&ten, &eight, &ten].map(|f| {
            said.say(&out, &f.as_ref(), &f.description());
            out.color_info().bits
        });
        assert_eq!(got, want, "{ten_bit:?}");
    }
}

/// A full-range 10-bit picture goes out in limited range: 0 to 64, 1023 to 940 (chroma to
/// 960), no colour staying 512.
#[test]
fn a_full_range_10_bit_picture_is_made_limited() {
    let make = Make {
        rotation: 0,
        ten_bit: true,
    };
    for (values, want) in [
        ([1023u16, 1023, 0], [940u16, 960, 64]),
        ([0, 512, 512], [64, 512, 512]),
    ] {
        let src = deep_picture(64, 32, ff::AVPixelFormat::AV_PIX_FMT_YUV422P10LE, &values);
        src.as_ref()
            .default_range(ff::AVColorRange::AVCOL_RANGE_JPEG);
        let s = make
            .sent(src.as_ref(), &mut None, &mut None, None, false)
            .unwrap();
        // (Within half a 10-bit level: the fraction is kept.)
        for (p, w) in s.precise.unwrap().iter().zip(want) {
            assert!(
                p.data[0].abs_diff(w << 6) <= 32,
                "{} for {}",
                p.data[0],
                w << 6
            );
        }
    }
}

/// A turned 10-bit picture: the sizes and layout are those of an 8-bit one turned.
#[test]
fn a_10_bit_picture_turns() {
    let (w, h) = (36usize, 20usize);
    let src = Frame::alloc(w, h, ff::AVPixelFormat::AV_PIX_FMT_YUV422P10LE).unwrap();
    for (i, pw) in [(0, w), (1, w / 2), (2, w / 2)] {
        let (p, stride) = src.plane(i);
        for r in 0..h {
            for x in 0..pw {
                // SAFETY: inside plane i: `pw` 16-bit samples in each of `h` rows.
                unsafe { *(p.add(r * stride) as *mut u16).add(x) = (64 + r * 40 + x) as u16 };
            }
        }
    }
    let of = |rotation: u16| {
        let make = Make {
            rotation,
            ten_bit: true,
        };
        make.sent(src.as_ref(), &mut None, &mut None, None, false)
            .unwrap()
    };
    let flat = of(0).precise.unwrap();
    let s = of(90);
    let p = s.precise.unwrap();
    assert_eq!((s.frame.width, s.frame.height), (h, w));
    let sizes = Fourcc::Shq2.plane_sizes(h, w);
    for ((p, q), size) in p.iter().zip(&*s.frame.planes).zip(sizes) {
        assert_eq!(
            (p.width, p.height, p.data.len()),
            (size.0, size.1, size.0 * size.1)
        );
        assert_eq!((q.width, q.height), size);
        assert!(q.data.is_empty());
    }
    // Counter-clockwise: the top left is what was the top right.
    assert_eq!(p[0].data[0], flat[0].data[w - 1]);
    assert_eq!(p[0].data[h - 1], flat[0].data[h * w - 1]);
}

/// A list's items keep their ids when they are replaced, given with them or not, so the one
/// playing is found again: the second of a file listed twice too.
#[test]
fn a_list_edited_finds_the_item_playing() {
    let make = |items: &[(&str, Option<u64>)]| -> Vec<ListItem> {
        items
            .iter()
            .map(|&(path, id)| ListItem {
                path: path.into(),
                seconds: 5.0,
                id,
            })
            .collect()
    };
    let ids = |items: &[ListItem]| items.iter().map(|i| i.id.unwrap()).collect::<Vec<_>>();
    let mut was = make(&[("a", None), ("b", None), ("a", None)]);
    list::number(&mut was, &[]);
    assert_eq!(ids(&was), [1, 2, 3]);
    // The second "a" plays; the list comes back by its files, one added in front.
    let mut new = make(&[("c", None), ("a", None), ("b", None), ("a", None)]);
    list::number(&mut new, &was);
    assert_eq!(ids(&new), [4, 1, 2, 3]);
    assert_eq!(list::place_of(&was, 2, &new), Some(3));
    // With the ids, in another order; an id given twice stays the first one's.
    let mut new = make(&[
        ("a", Some(3)),
        ("a", Some(3)),
        ("b", Some(2)),
        ("a", Some(1)),
    ]);
    list::number(&mut new, &was);
    assert_eq!(ids(&new), [3, 4, 2, 1]);
    assert_eq!(list::place_of(&was, 2, &new), Some(0));
    // One "a" fewer: the one there is. None: nowhere.
    let mut new = make(&[("b", None), ("a", None)]);
    list::number(&mut new, &was);
    assert_eq!(list::place_of(&was, 2, &new), Some(1));
    let mut new = make(&[("b", None)]);
    list::number(&mut new, &was);
    assert_eq!(list::place_of(&was, 2, &new), None);
}

/// A list going from an 8-bit file to a 10-bit one and back tells the output each item's
/// bits before its first picture, and hands over 16-bit samples with the 10-bit one's
/// pictures only; with the setting off, 8 bits throughout. (The files are YUV4MPEG2, made
/// here.)
#[test]
fn a_list_tells_each_items_bits() {
    use idn_open_protocol::api::{PublisherConfig, TappedFrame};
    let dir = idn_common::testing::TempDir::new("list-bits");
    let (w, h) = (32usize, 16usize);
    let clip = |name: &str, chroma: &str, sample: &dyn Fn(u16) -> Vec<u8>| {
        let mut b = format!("YUV4MPEG2 W{w} H{h} F25:1 Ip A1:1 C{chroma}\n").into_bytes();
        for _ in 0..5 {
            b.extend(b"FRAME\n");
            b.extend(sample(514).repeat(w * h));
            b.extend(sample(512).repeat(w * h / 2));
        }
        let path = dir.join(name);
        std::fs::write(&path, b).unwrap();
        ListItem {
            path: path.to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        }
    };
    let eight = clip("eight.y4m", "420mpeg2", &|v| vec![(v >> 2) as u8]);
    let ten = clip("ten.y4m", "420p10", &|v| v.to_le_bytes().to_vec());
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let out = Arc::new(Output::new(&publisher, OutputConfig::new("Bits")).unwrap());
    let seen: Arc<Mutex<Vec<Option<u16>>>> = Arc::default();
    let s = seen.clone();
    let _tap = out.tap(move |f: &TappedFrame| {
        if !f.planes.is_empty() {
            s.lock_ok().push(f.precise.as_ref().map(|p| p[0].data[0]));
        }
    });
    let ffmpeg = Arc::new(Ffmpeg::probe());
    let onto = list::Onto::new(out.clone());
    for (item, ten_bit, bits) in [
        (&eight, true, 8),
        (&ten, true, 10),
        (&eight, true, 8),
        (&ten, false, 8),
    ] {
        seen.lock_ok().clear();
        let stop = Arc::new(AtomicBool::new(false));
        let playing = list::start(item, &onto, &ffmpeg, false, true, ten_bit, stop).unwrap();
        assert_eq!(out.color_info().bits, bits, "told as it starts");
        let end = Instant::now() + Duration::from_secs(10);
        while seen.lock_ok().is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        playing.stop();
        let seen = seen.lock_ok();
        assert!(!seen.is_empty(), "{} played", item.path);
        let want = (bits == 10).then_some(514 << 6);
        assert!(seen.iter().all(|p| *p == want), "{bits} bits: {seen:?}");
        assert_eq!(out.color_info().bits, bits, "and of its pictures");
    }
}

/// A 10-bit picture takes twice an 8-bit one's memory (no 8-bit copy of it waits beside it);
/// pictures are read ahead while another fits the player's memory, two of them whatever their size.
#[test]
fn pictures_read_ahead_are_held_to_their_memory() {
    let (w, h) = (2562, 1442);
    let src = deep_picture(w, h, ff::AVPixelFormat::AV_PIX_FMT_P010LE, &[514 << 6; 3]);
    let sent = |ten_bit| {
        let make = Make {
            rotation: 0,
            ten_bit,
        };
        make.sent(src.as_ref(), &mut None, &mut None, None, false)
            .unwrap()
            .bytes()
    };
    let samples = w * h * 3 / 2;
    assert_eq!((sent(false), sent(true)), (samples, 2 * samples));

    use super::play_video::room;
    let of = |n: usize, bytes: usize, mb| room(std::iter::repeat_n(bytes, n), mb);
    // 2160p in 10 bits: ten are 249 MB, an eleventh would be past 256.
    let ten = 2 * 3840 * 2160 * 3 / 2;
    let mb = PlayerConfig::default().read_ahead_mb;
    assert!(of(9, ten, mb));
    assert!(!of(10, ten, mb));
    // In 8 bits: the 18 of 300 ms at 60 pictures a second.
    assert!(of(17, ten / 2, mb));
    // Never fewer than two.
    assert!(of(0, ten, 1) && of(1, ten, 1) && of(1, ten, 0));
    assert!(!of(2, ten, 1));
}

/// A file at an address this side listens at: the first caller's clip is what plays, all of
/// it. (Opened twice before it played, it was the second caller's: the first one's was
/// taken and dropped.)
#[test]
fn the_first_callers_clip_plays() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let url = format!("tcp://127.0.0.1:{port}?listen=1");
        let clip = MediaFile::open(url, &PlayerConfig::default()).and_then(|mut f| {
            let mut bytes = 0;
            while let Some(p) = f.demux.read()? {
                bytes += p.data.len();
            }
            Ok(bytes)
        });
        let _ = tx.send(clip.map_err(|e| e.to_string()));
    });
    let size = call_with_silence(port);
    let got = rx.recv_timeout(Duration::from_secs(10));
    assert_eq!(got, Ok(Ok(size)));
}

/// The wait for a sender ends once its flag is set, and the port is free again.
#[test]
fn a_wait_for_a_sender_can_be_ended() {
    let port = idn_common::testing::test_port();
    let url = format!("tcp://127.0.0.1:{port}?listen=1");
    assert!(waits_for_caller(&url));
    assert!(!waits_for_caller("http://h/a.mp4") && !waits_for_caller("a?listen=1.mp4"));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let until = stop.clone();
    std::thread::spawn(move || {
        let got = MediaFile::open_until(url, &PlayerConfig::default(), until);
        let _ = tx.send(got.is_err());
    });
    assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    stop.store(true, Ordering::Relaxed);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
    std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
}

/// Calls the listener at `port` (within 5 s) and sends it a second of silence as a WAV file
/// (48 kHz, mono, 16 bits); the bytes of its sound.
fn call_with_silence(port: u16) -> usize {
    use std::io::Write as _;
    let size = 96_000u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + size).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    for v in [1u16, 1] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    for v in [48_000u32, 96_000] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    for v in [2u16, 16] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&size.to_le_bytes());
    wav.resize(wav.len() + size as usize, 0);
    let start = Instant::now();
    let mut caller = loop {
        match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if start.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(e) => panic!("connecting: {e}"),
        }
    };
    caller.write_all(&wav).unwrap();
    size as usize
}

/// An address with no picture in what it sends: the error says so without the address's
/// secret.
#[test]
fn an_address_without_a_picture_keeps_its_secret() {
    let port = idn_common::testing::test_port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let got = still(format!("tcp://127.0.0.1:{port}?listen=1&key=hidden"));
        let _ = tx.send(got.map(|_| ()).map_err(|e| e.to_string()));
    });
    call_with_silence(port);
    let got = rx.recv_timeout(Duration::from_secs(10)).expect("answered");
    let e = got.expect_err("it has no picture");
    assert!(e.contains("no picture") && e.contains("127.0.0.1"), "{e}");
    assert!(!e.contains("hidden"), "{e}");
}

/// A list whose item listens for a sender ends at once when it is dropped (the drop waited
/// for a sender, for good).
#[test]
fn a_list_waiting_for_a_sender_can_be_dropped() {
    use idn_open_protocol::api::PublisherConfig;
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let item = ListItem {
        path: format!(
            "tcp://127.0.0.1:{}?listen=1",
            idn_common::testing::test_port()
        ),
        seconds: 1.0,
        id: None,
    };
    let list = ListPlayer::open(
        &publisher,
        OutputConfig::new("Waits"),
        vec![item],
        Arc::new(Ffmpeg::probe()),
        ListConfig::default(),
    )
    .unwrap();
    waits_for_its_sender(&list);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(list);
        let _ = tx.send(());
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(()), "dropped");
}

/// Waits until `list` waits for an item's sender (an address): that item's stop flag.
fn waits_for_its_sender(list: &ListPlayer) -> Arc<AtomicBool> {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((path, stop)) = list.opening()
            && path.contains("listen=1")
        {
            return stop;
        }
        assert!(Instant::now() < end, "waiting for its sender");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A list whose item listens for a sender does what it is told at once: the item is given
/// up, and that is no failure of its. (Next, previous, goto and restart waited until a
/// sender came, for good.) Only what leaves the item gives it up.
#[test]
fn a_list_waiting_for_a_sender_does_what_it_is_told() {
    use idn_open_protocol::api::PublisherConfig;
    let dir = idn_common::testing::TempDir::new("list-leaves");
    let (w, h) = (32usize, 16usize);
    let mut clip = format!("YUV4MPEG2 W{w} H{h} F25:1 Ip A1:1 C420mpeg2\n").into_bytes();
    for _ in 0..5 {
        clip.extend(b"FRAME\n");
        clip.extend([128u8].repeat(w * h * 3 / 2));
    }
    let path = dir.join("clip.y4m");
    std::fs::write(&path, clip).unwrap();
    let item = |path: String| ListItem {
        path,
        seconds: 1.0,
        id: None,
    };
    let clip = item(path.to_string_lossy().into_owned());
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let ffmpeg = Arc::new(Ffmpeg::probe());
    // A list of an item that waits and the clip, waiting.
    let waiting = |name: &str| {
        let listens = item(format!(
            "tcp://127.0.0.1:{}?listen=1",
            idn_common::testing::test_port()
        ));
        let list = ListPlayer::open(
            &publisher,
            OutputConfig::new(name),
            vec![listens, clip.clone()],
            ffmpeg.clone(),
            ListConfig::default(),
        )
        .unwrap();
        let stop = waits_for_its_sender(&list);
        (list, stop)
    };
    let clip_plays = |list: &ListPlayer, what: &str| {
        let end = Instant::now() + Duration::from_secs(10);
        while list.status().item.as_ref() != Some(&clip.path) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let st = list.status();
        assert_eq!(st.item.as_ref(), Some(&clip.path), "{what}");
        assert_eq!((st.error, st.skipped), (None, None), "{what}: no failure");
    };
    let (list, _) = waiting("Next");
    list.next();
    clip_plays(&list, "next");
    let (list, _) = waiting("Previous");
    list.previous();
    clip_plays(&list, "previous");
    let (list, _) = waiting("Goto");
    list.goto(1);
    clip_plays(&list, "goto");
    let (list, _) = waiting("Items");
    list.set_items(vec![clip.clone()]).unwrap();
    clip_plays(&list, "its item taken out");
    // Begun again: another wait for its sender.
    let (list, first) = waiting("Restart");
    list.restart();
    assert!(first.load(Ordering::Relaxed), "the wait given up");
    let end = Instant::now() + Duration::from_secs(10);
    while Arc::ptr_eq(&first, &waits_for_its_sender(&list)) {
        assert!(Instant::now() < end, "begun again");
        std::thread::sleep(Duration::from_millis(5));
    }
    // What doesn't leave the item leaves it waiting.
    let (list, stop) = waiting("Stays");
    list.pause();
    list.resume();
    list.goto(9);
    let mut items = list.items();
    items.reverse();
    list.set_items(items).unwrap();
    assert!(!stop.load(Ordering::Relaxed), "still waited for");
}

/// A looped video without sound sought to its last picture gives one picture in that pass:
/// it isn't a still for that, and its next pass has them all. (It stood on that picture for
/// good.) A file of one picture is one, again after a seek too.
#[test]
fn a_video_sought_to_its_last_picture_is_no_still() {
    use idn_open_protocol::api::PublisherConfig;
    let dir = idn_common::testing::TempDir::new("no-still");
    let (w, h) = (32usize, 16usize);
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let out = Arc::new(Output::new(&publisher, OutputConfig::new("No still")).unwrap());
    let ffmpeg = Arc::new(Ffmpeg::probe());
    // A player of a clip of `n` pictures (YUV4MPEG2, 25 a second), run by hand.
    let player = |n: u8| {
        let mut b = format!("YUV4MPEG2 W{w} H{h} F25:1 Ip A1:1 C420mpeg2\n").into_bytes();
        for i in 0..n {
            b.extend(b"FRAME\n");
            b.extend([40 + 20 * i].repeat(w * h));
            b.extend([128u8].repeat(w * h / 2));
        }
        let path = dir.join(format!("{n}.y4m"));
        std::fs::write(&path, b).unwrap();
        let demux = Demuxer::open(&path.to_string_lossy()).unwrap();
        let status = PlayerStatus::first(true, None, None, Err("off".into()));
        let ctl = Control::new(status, demux.stop_flag());
        // (Paused: nothing is late, however long the test takes.)
        let cfg = PlayerConfig {
            looped: true,
            pass_through: false,
            compressed: false,
            paused: true,
            decoder: Some(crate::DecoderChoice::Software),
            ..Default::default()
        };
        Play::new(
            demux,
            Some(0),
            None,
            None,
            out.clone(),
            ctl,
            cfg,
            ffmpeg.clone(),
        )
    };
    let to_end = |p: &mut Play| {
        while !p.at_end {
            p.read_one().unwrap();
        }
        p.pass_pictures
    };
    let mut video = player(5);
    video.restart(160_000).unwrap();
    assert_eq!(to_end(&mut video), 1, "its last picture alone");
    assert!(video.loop_around().unwrap());
    assert!(video.still.is_none(), "a video, not a still");
    assert_eq!(to_end(&mut video), 5, "the next pass whole");
    let mut still = player(1);
    assert_eq!(to_end(&mut still), 1);
    assert!(still.loop_around().unwrap());
    assert!(still.still.is_some(), "a still");
    still.restart(0).unwrap();
    assert_eq!(to_end(&mut still), 1, "read again");
    assert!(still.loop_around().unwrap());
    assert!(still.still.is_some(), "and a still again");
}

/// A decoder that never returns, and a playing thread that ends by a panic, are seen while
/// the rest of the program goes on; playing, pausing and being at the end are fine. (One test:
/// the look is at every player of the process.)
#[test]
fn a_player_that_hangs_or_dies_is_seen() {
    use idn_open_protocol::api::PublisherConfig;
    static LET_GO: AtomicBool = AtomicBool::new(false);
    fn hangs() {
        while !LET_GO.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn dies() {
        panic!("the decoder's fault");
    }
    let dir = idn_common::testing::TempDir::new("player-hangs");
    let (w, h) = (32usize, 16usize);
    let mut clip = format!("YUV4MPEG2 W{w} H{h} F25:1 Ip A1:1 C420mpeg2\n").into_bytes();
    for _ in 0..10 {
        clip.extend(b"FRAME\n");
        clip.extend([128u8].repeat(w * h * 3 / 2));
    }
    let path = dir.join("clip.y4m");
    std::fs::write(&path, clip).unwrap();
    let publisher = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let ffmpeg = Arc::new(Ffmpeg::probe_decoders(true, || {}));
    let plays = |name: &str, looped: bool| {
        let cfg = PlayerConfig {
            looped,
            pass_through: false,
            compressed: false,
            ..Default::default()
        };
        let out = OutputConfig::new(name);
        FilePlayer::open(&publisher, out, &path, ffmpeg.clone(), cfg).unwrap()
    };
    let mut watch = Watch::default();
    // (Longer than any of a player's own waits, also on a loaded machine.)
    let every = Duration::from_millis(500);
    let mut look = || {
        std::thread::sleep(every);
        watch.look(every)
    };
    let within = |look: &mut dyn FnMut() -> Look, wanted: Look| {
        let end = Instant::now() + Duration::from_secs(20);
        while look() != wanted {
            assert!(Instant::now() < end, "{wanted:?}");
        }
    };
    let other = plays("Another", true);
    let ended = plays("Ends", false);
    let p = plays("Hangs", true);
    within(&mut look, Look::Moves);
    p.pause();
    let end = Instant::now() + Duration::from_secs(20);
    while ended.status().state != PlayerState::Ended {
        assert!(Instant::now() < end, "its end");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(look(), Look::Moves, "paused, and at its end");
    *p.ctl.fault.lock_ok() = Some(hangs);
    p.resume();
    within(&mut look, Look::Stands);
    assert_eq!(
        p.status().state,
        PlayerState::Playing,
        "it says nothing of it"
    );
    assert_eq!(other.status().state, PlayerState::Playing);
    *p.ctl.fault.lock_ok() = None;
    LET_GO.store(true, Ordering::Relaxed);
    within(&mut look, Look::Moves);
    *p.ctl.fault.lock_ok() = Some(dies);
    within(&mut look, Look::Died);
    drop(p);
    within(&mut look, Look::Moves);
}

/// A measured decoder is saved off the thread that measured: the save is synced to the
/// disk, and the player's own thread takes no pause while it waits there.
#[test]
fn a_decoder_is_remembered_off_the_callers_thread() {
    let key = "v4 none 2x2 1fps ?M";
    let was = remembered(key);
    let now = was != Some(true);
    // Another rewrite under way: the save can't start.
    let held = REWRITING.lock_ok();
    remember_later(key.to_owned(), now);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        remembered(key),
        was,
        "nothing written yet, and the caller is back"
    );
    drop(held);
    let end = Instant::now() + Duration::from_secs(10);
    while remembered(key) != Some(now) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(remembered(key), Some(now));
}
