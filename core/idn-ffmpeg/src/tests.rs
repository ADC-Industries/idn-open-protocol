use super::*;

/// A P010 picture (10-bit values in the high bits, Cb Cr interleaved) comes out as each
/// sample rounded to 8 bits, Cb and Cr apart; odd sizes too. The file player's frames
/// (`FrameRef::planes_420`) give the same: one converter.
#[test]
fn p010_comes_out_rounded() {
    for (w, h) in [(8usize, 4usize), (37, 9)] {
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let (ys, cs) = (2 * w + 6, 4 * cw + 2);
        let y: Vec<u8> = (0..ys * h).map(|i| (i * 13 + 1) as u8).collect();
        let c: Vec<u8> = (0..cs * ch).map(|i| (i * 7 + 5) as u8).collect();
        let pic = ffi::Picture {
            format: ff::AVPixelFormat::AV_PIX_FMT_P010LE,
            width: w,
            height: h,
            planes: [(&y[..], ys), (&c[..], cs), (&[][..], 0)],
            color_range: 1,
            colorspace: 9,
            uncached: false,
        };
        let d = from_ffmpeg(pic).unwrap();
        // (value + half a step, saturated, then the high byte)
        let round = |s: &[u8], at: usize| {
            (u16::from_le_bytes([s[at], s[at + 1]]).saturating_add(0x80) >> 8) as u8
        };
        for r in 0..h {
            for x in 0..w {
                assert_eq!(d.planes[0].data[r * w + x], round(&y, r * ys + 2 * x));
            }
        }
        for r in 0..ch {
            for x in 0..cw {
                assert_eq!(d.planes[1].data[r * cw + x], round(&c, r * cs + 4 * x));
                assert_eq!(d.planes[2].data[r * cw + x], round(&c, r * cs + 4 * x + 2));
            }
        }
        assert_eq!(d.matrix, Some("bt_2020"));
        assert_eq!(d.full_range, Some(false));
    }
    // 10 bits in the low bits, rounded the same way; a plane too short is an error.
    let (w, h) = (6usize, 4usize);
    let v = |n: usize, s: u16| -> Vec<u8> {
        (0..n).flat_map(|i| (s + i as u16).to_le_bytes()).collect()
    };
    let (y, cb, cr) = (v(w * h, 64), v(3 * 2, 500), v(3 * 2, 1021));
    let pic = |cr: &[u8]| -> io::Result<Decoded> {
        from_ffmpeg(ffi::Picture {
            format: ff::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
            width: w,
            height: h,
            planes: [(&y[..], 2 * w), (&cb[..], 6), (cr, 6)],
            color_range: 0,
            colorspace: 0,
            uncached: false,
        })
    };
    let d = pic(&cr).unwrap();
    assert_eq!(d.planes[0].data[0], 16);
    // 1026: above 10 bits, saturated at 255.
    assert_eq!(d.planes[2].data[5], 255);
    assert!(pic(&cr[..4]).is_err());
}

/// The software decoders' other formats (4:2:2, 4:4:4, 10 and 12 bits, JPEG's) come out as
/// 8-bit 4:2:0 too, the chroma averaged: a 4:4:4 stream gave no picture at all.
#[test]
fn software_formats_come_out_as_420() {
    use ff::AVPixelFormat::*;
    let (w, h) = (7usize, 5usize);
    for (format, over, wide, tall) in [
        (AV_PIX_FMT_YUV420P, 0, false, false),
        (AV_PIX_FMT_YUV422P, 0, false, true),
        (AV_PIX_FMT_YUV444P, 0, true, true),
        (AV_PIX_FMT_YUVJ422P, 0, false, true),
        (AV_PIX_FMT_YUVJ444P, 0, true, true),
        (AV_PIX_FMT_YUV420P10LE, 2, false, false),
        (AV_PIX_FMT_YUV422P10LE, 2, false, true),
        (AV_PIX_FMT_YUV444P10LE, 2, true, true),
        (AV_PIX_FMT_YUV420P12LE, 4, false, false),
        (AV_PIX_FMT_YUV422P12LE, 4, false, true),
        (AV_PIX_FMT_YUV444P12LE, 4, true, true),
    ] {
        let value = |i: usize, x: usize, r: usize| 20 + 50 * i + 5 * x + 7 * r;
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let (sw, sh) = (if wide { w } else { cw }, if tall { h } else { ch });
        let f = ffi::Frame::alloc(w, h, format).unwrap();
        for i in 0..3 {
            let (pw, ph) = if i == 0 { (w, h) } else { (sw, sh) };
            let (d, stride) = f.plane(i);
            for r in 0..ph {
                for x in 0..pw {
                    let v = value(i, x, r) << over;
                    // SAFETY: sample (x, r) of plane i, inside the frame allocated for this
                    // format and size.
                    unsafe {
                        if over == 0 {
                            *d.add(r * stride + x) = v as u8;
                        } else {
                            let s = (v as u16).to_le_bytes();
                            *d.add(r * stride + 2 * x) = s[0];
                            *d.add(r * stride + 2 * x + 1) = s[1];
                        }
                    }
                }
            }
        }
        let sw_frame = ffi::Frame::new().unwrap();
        let d = ffi::picture_of(&f, &sw_frame, from_ffmpeg)
            .unwrap()
            .unwrap_or_else(|e| panic!("{format:?}: {e}"));
        assert_eq!((d.width, d.height), (w, h));
        for (i, p) in d.planes.iter().enumerate() {
            let size = if i == 0 { (w, h) } else { (cw, ch) };
            assert_eq!((p.width, p.height), size, "{format:?} plane {i}");
            assert_eq!(p.data.len(), size.0 * size.1);
            for r in 0..p.height {
                for x in 0..p.width {
                    let of = |halved: bool, at: usize, n: usize| {
                        if halved && i > 0 {
                            [2 * at, (2 * at + 1).min(n - 1)]
                        } else {
                            [at, at]
                        }
                    };
                    let (xs, rs) = (of(wide, x, w), of(tall, r, h));
                    let sum: usize = rs
                        .iter()
                        .flat_map(|&r| xs.iter().map(move |&x| value(i, x, r)))
                        .sum();
                    assert_eq!(
                        p.data[r * p.width + x] as usize,
                        (sum + 2) / 4,
                        "{format:?} plane {i} ({x}, {r})"
                    );
                }
            }
        }
        let jpeg = matches!(format, AV_PIX_FMT_YUVJ422P | AV_PIX_FMT_YUVJ444P);
        assert_eq!(d.full_range, jpeg.then_some(true), "{format:?}");
    }
    // RGB needs a matrix: refused, named.
    let f = ffi::Frame::alloc(w, h, AV_PIX_FMT_GBRP).unwrap();
    let e = ffi::picture_of(&f, &ffi::Frame::new().unwrap(), from_ffmpeg)
        .unwrap()
        .unwrap_err();
    assert!(e.to_string().contains("GBRP"), "{e}");
}

/// The chroma split and the streaming copy give what plain loops give, for any
/// length and alignment.
#[test]
fn split_and_copy_match_plain_loops() {
    let src: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
    for off in 0..3 {
        for n in [0, 1, 15, 16, 17, 33, 100, 497] {
            let s = &src[off..off + 2 * n];
            let (mut a, mut b) = (vec![0; n], vec![0; n]);
            split_pairs(s, &mut a, &mut b);
            for k in 0..n {
                assert_eq!((a[k], b[k]), (s[2 * k], s[2 * k + 1]), "n {n} off {off}");
            }
            let mut d = vec![0; 2 * n];
            ffi::copy_uncached(&mut d, s);
            assert_eq!(d, s);
        }
    }
}

/// The CPU H.264 fallback (idn-node.md §N.13): an I-frame from a test picture, also as I420
/// (OpenH264's input) when that encoder is the one here.
#[test]
fn the_cpu_h264_encoder_encodes() {
    let ff = Ffmpeg::probe_device(None);
    let Some(b) = ff.cpu_h264() else {
        idn_common::testing::skip("ffmpeg", "no CPU H.264 encoder in this FFmpeg");
        return;
    };
    let mut e = open_encoder(&None, b, &test_config(Codec::H264)).unwrap();
    let mut out = Vec::new();
    for i in 0..5 {
        out.extend(e.encode(&test_picture(), Fourcc::Shq2, i, i == 0).unwrap());
    }
    assert!(out.first().is_some_and(|f| f.keyframe), "{b:?}");
    eprintln!("{b:?}: {} access units", out.len());
}

/// Closed captions given for the next picture are in that picture's access unit (an SEI
/// message with the A/53 captions) and in no other.
#[test]
fn a_pictures_captions_are_in_its_access_unit() {
    let Ok(mut e) = open_encoder(&None, Backend::X264, &test_config(Codec::H264)) else {
        idn_common::testing::skip("ffmpeg", "no libx264 in this FFmpeg");
        return;
    };
    let pair = [0xfc, 0x94, 0x2c];
    let mut units = Vec::new();
    for i in 0..4 {
        if i % 2 == 1 {
            e.captions_next(&pair);
        }
        units.extend(e.encode(&test_picture(), Fourcc::Shq2, i, i == 0).unwrap());
    }
    // (Tuned for no delay: a unit for each picture.)
    assert_eq!(units.len(), 4);
    for (i, u) in units.iter().enumerate() {
        // "GA94", captions (3), how many pairs in the low five bits, a byte unused.
        let at = u.data.windows(5).position(|w| w == b"GA94\x03");
        assert_eq!(at.is_some(), i % 2 == 1, "picture {i}");
        if let Some(at) = at {
            assert_eq!(u.data[at + 5] & 0x1f, 1, "one pair");
            assert_eq!(u.data[at + 7..at + 10], pair);
        }
    }
}

/// The 4:2:2 and 4:2:0 fast paths give what the general average gives.
#[test]
fn nv12_fast_paths_match_the_general_average() {
    let mut seed = 3u32;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as u8
    };
    for (w, h, ch) in [
        (64usize, 36usize, 36usize),
        (63, 35, 35),
        (64, 36, 18),
        (63, 35, 18),
    ] {
        let cw = w.div_ceil(2);
        let mut plane = |pw: usize, ph: usize| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph).map(|_| rnd()).collect(),
        };
        let planes = vec![plane(w, h), plane(cw, ch), plane(cw, ch)];
        let f = ffi::Frame::nv12(w, h).unwrap();
        to_nv12(&planes, &f);
        let (duv, suv) = f.plane(1);
        let fy = if ch < h { 1 } else { 2 };
        for j in 0..h.div_ceil(2) {
            let (r0, r1) = ((j * fy).min(ch - 1), (j * fy + fy - 1).min(ch - 1));
            for i in 0..cw {
                for (k, p) in planes[1..].iter().enumerate() {
                    let at = |r: usize| p.data[r * cw + i] as u32;
                    let want = ((2 * at(r0) + 2 * at(r1) + 2) / 4) as u8;
                    // SAFETY: inside the NV12 frame's CbCr plane (row j < ch, byte 2i + k < 2 cw).
                    let got = unsafe { *duv.add(j * suv + 2 * i + k) };
                    assert_eq!(got, want, "{w}x{h} chroma rows {ch}: ({i}, {j}) plane {k}");
                }
            }
        }
    }
}

/// I420 written at once is the NV12 picture's planes, deinterleaved (one chroma rule for
/// both, a 4:4:4 picture too).
#[test]
fn i420_at_once_matches_nv12() {
    let mut seed = 7u32;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as u8
    };
    for (w, h, cw, ch) in [
        (64usize, 36usize, 32usize, 36usize),
        (63, 35, 32, 35),
        (64, 36, 32, 18),
        (63, 35, 32, 18),
        (63, 35, 63, 35),
    ] {
        let mut plane = |pw: usize, ph: usize| Plane {
            width: pw,
            height: ph,
            data: (0..pw * ph).map(|_| rnd()).collect(),
        };
        let planes = vec![plane(w, h), plane(cw, ch), plane(cw, ch)];
        let (nv12, i420) = (
            ffi::Frame::nv12(w, h).unwrap(),
            ffi::Frame::i420(w, h).unwrap(),
        );
        to_nv12(&planes, &nv12);
        to_i420(&planes, &i420);
        let (ow, oh) = (w.div_ceil(2), h.div_ceil(2));
        // SAFETY: rows inside both frames' planes (w × h luma, ow × oh chroma; NV12's
        // chroma 2 ow wide).
        unsafe {
            let ((ny, nys), (nuv, nuvs)) = (nv12.plane(0), nv12.plane(1));
            let (iy, iys) = i420.plane(0);
            for r in 0..h {
                let a = std::slice::from_raw_parts(ny.add(r * nys), w);
                let b = std::slice::from_raw_parts(iy.add(r * iys), w);
                assert_eq!(a, b, "{w}x{h}: luma row {r}");
            }
            for k in 0..2 {
                let (ip, ips) = i420.plane(1 + k);
                for r in 0..oh {
                    let uv = std::slice::from_raw_parts(nuv.add(r * nuvs), 2 * ow);
                    let want: Vec<u8> = uv.iter().skip(k).step_by(2).copied().collect();
                    let got = std::slice::from_raw_parts(ip.add(r * ips), ow);
                    assert_eq!(
                        got,
                        &want[..],
                        "{w}x{h} chroma {cw}x{ch}: plane {} row {r}",
                        1 + k
                    );
                }
            }
        }
    }
}

/// An 8-bit picture that doesn't fit the encoder (a chroma plane empty, short, or of
/// another size than its partner) and a 16-bit one of another width are errors, never a
/// panic on the encode thread nor a sheared picture.
#[test]
fn pictures_that_dont_fit_are_refused() {
    let p = |w: usize, h: usize, n: usize| Plane {
        width: w,
        height: h,
        data: vec![128; n],
    };
    let size = (64, 36);
    assert!(
        check_planes(
            &[p(64, 36, 64 * 36), p(32, 36, 32 * 36), p(32, 36, 32 * 36)],
            size
        )
        .is_ok()
    );
    assert!(
        check_planes(
            &[p(64, 36, 64 * 36), p(32, 18, 32 * 18), p(32, 18, 32 * 18)],
            size
        )
        .is_ok()
    );
    for bad in [
        [p(64, 36, 64 * 36), p(32, 0, 0), p(32, 0, 0)],
        [p(64, 36, 64 * 36), p(0, 36, 0), p(0, 36, 0)],
        [p(64, 36, 64 * 36), p(32, 36, 10), p(32, 36, 32 * 36)],
        [p(64, 36, 64 * 36), p(32, 36, 32 * 36), p(32, 18, 32 * 18)],
        [p(64, 36, 100), p(32, 36, 32 * 36), p(32, 36, 32 * 36)],
        [p(32, 36, 32 * 36), p(16, 36, 16 * 36), p(16, 36, 16 * 36)],
    ] {
        assert!(check_planes(&bad, size).is_err());
    }
    use idn_open_protocol::shq::Plane16;
    let q = |w: usize, h: usize| Plane16 {
        width: w,
        height: h,
        data: vec![1 << 15; w * h],
    };
    // 4:2:2 and 4:2:0, odd sizes too; a taller chroma plane taken at the picture's rows.
    assert_eq!(
        check_planes16(&[q(64, 36), q(32, 36), q(32, 36)], size).unwrap(),
        36
    );
    assert_eq!(
        check_planes16(&[q(64, 36), q(32, 18), q(32, 18)], size).unwrap(),
        18
    );
    assert_eq!(
        check_planes16(&[q(63, 35), q(32, 18), q(32, 18)], (63, 35)).unwrap(),
        18
    );
    assert_eq!(
        check_planes16(&[q(64, 36), q(32, 40), q(32, 40)], size).unwrap(),
        36
    );
    // Wider (enough data, but read at the encoder's width: sheared), narrower chroma,
    // 4:2:0 rows of another count, too few planes.
    assert!(check_planes16(&[q(80, 36), q(40, 36), q(40, 36)], size).is_err());
    assert!(check_planes16(&[q(64, 36), q(16, 36), q(16, 36)], size).is_err());
    assert!(check_planes16(&[q(64, 36), q(32, 20), q(32, 20)], size).is_err());
    assert!(check_planes16(&[q(64, 36), q(32, 36)], size).is_err());
}

/// The pts each access unit goes out with is its own picture's, though the encoder gives
/// it out later (a pipelined GPU encoder): late packets kept their times as the newest.
#[test]
fn late_access_units_keep_their_own_pictures_times() {
    let mut pipe: std::collections::VecDeque<(i64, i64)> =
        [(0, 1000), (1, 4000), (2, 7000), (3, 10_000)].into();
    assert_eq!(pts_of(&mut pipe, 0), Some(1000));
    // Picture 1 gave nothing (dropped): skipped on the way to 2.
    assert_eq!(pts_of(&mut pipe, 2), Some(7000));
    // An index not (or no longer) known: none, the later pictures kept.
    assert_eq!(pts_of(&mut pipe, 1), None);
    assert_eq!(pts_of(&mut pipe, i64::MIN), None);
    assert_eq!(pts_of(&mut pipe, 3), Some(10_000));
    assert!(pipe.is_empty());
}

#[test]
fn av1_sequence_headers_are_found() {
    // Temporal delimiter (type 2, size 0), sequence header (type 1, size 3), frame.
    let tu = [0x12, 0x00, 0x0a, 0x03, 1, 2, 3, 0x32, 0x01, 9];
    assert_eq!(av1_sequence_header(&tu).unwrap(), [0x0a, 0x03, 1, 2, 3]);
    assert_eq!(av1_sequence_header(&[0x12, 0x00]), None);
    assert_eq!(av1_sequence_header(&[0x0a, 0x09, 1]), None, "truncated");
}

/// Damaged compressed video never crashes a decoder (FFmpeg's, through our FFI): every
/// decoder here is fed real H.264 access units cut short, with bits flipped, garbage and
/// nothing; each call gives a picture, nothing or an error. Then a clean keyframe still
/// decodes.
#[test]
fn damaged_access_units_never_crash_a_decoder() {
    use idn_open_protocol::codec::DecoderFactory;
    let ff = Ffmpeg::probe_device(None);
    let Some(b) = ff.cpu_h264() else {
        idn_common::testing::skip("ffmpeg", "no CPU H.264 encoder in this FFmpeg");
        return;
    };
    let mut e = open_encoder(&None, b, &test_config(Codec::H264)).unwrap();
    let mut units = Vec::new();
    for i in 0..8 {
        units.extend(e.encode(&test_picture(), Fourcc::Shq2, i, i == 0).unwrap());
    }
    assert!(units.first().is_some_and(|u| u.keyframe));
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for codec in DecoderFactory::codecs(&ff) {
        let Ok(mut d) = DecoderFactory::open(&ff, codec) else {
            continue;
        };
        let mut pts = 0i64;
        let mut feed =
            |d: &mut Box<dyn idn_open_protocol::codec::VideoDecoder>, data: &[u8], key: bool| {
                pts += 1;
                let got = matches!(d.decode(data, key, pts), Ok(Some(_)));
                got || matches!(d.poll(), Ok(Some(_)))
            };
        for u in &units {
            let n = u.data.len();
            for cut in [0, 1, 4, n / 3, n / 2, n.saturating_sub(1)] {
                feed(&mut d, &u.data[..cut.min(n)], u.keyframe);
            }
            for _ in 0..8 {
                let mut x = u.data.clone();
                for _ in 0..1 + next() % 8 {
                    let i = (next() as usize) % x.len().max(1);
                    if let Some(b) = x.get_mut(i) {
                        *b ^= 1 << (next() % 8);
                    }
                }
                feed(&mut d, &x, u.keyframe);
            }
        }
        for _ in 0..50 {
            let n = (next() % 4096) as usize;
            let g: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            feed(&mut d, &g, next() % 2 == 0);
        }
        if codec == Codec::H264 {
            // Recovered: the clean stream from its keyframe gives pictures again.
            let mut pictures = 0;
            for u in &units {
                pictures += feed(&mut d, &u.data, u.keyframe) as usize;
            }
            for _ in 0..10 {
                pictures += matches!(d.poll(), Ok(Some(_))) as usize;
            }
            assert!(
                pictures > 0,
                "{codec:?}: no picture from a clean stream after damage"
            );
        }
        eprintln!("{codec:?}: damaged access units survived");
    }
}

/// A file that isn't media (a text file with a video's name, an empty one, one cut off in
/// its header) is an error from the demuxer, not a crash.
#[test]
fn a_file_that_is_not_media_is_an_error() {
    let dir = idn_common::testing::TempDir::new("ff-notmedia");
    for (name, bytes) in [
        ("text.mp4", b"this is not a video".to_vec()),
        ("empty.mov", Vec::new()),
        ("cut.mkv", vec![0x1a, 0x45, 0xdf, 0xa3, 0x01, 0x00]),
    ] {
        let p = dir.join(name);
        std::fs::write(&p, &bytes).unwrap();
        let r = ffi::Demuxer::open(&p.to_string_lossy());
        if let Ok(d) = &r {
            // Opened (FFmpeg guesses generously): nothing to play in it, then.
            assert!(
                d.streams.iter().all(|s| !s.video),
                "{name}: a video stream in nothing"
            );
        }
    }
    assert!(ffi::Demuxer::open(&dir.join("missing.mp4").to_string_lossy()).is_err());
}
