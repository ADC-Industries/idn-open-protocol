use super::*;

/// Coefficients read on the CPU and reconstructed from them give exactly what
/// `decode` gives: every layout, sizes not a multiple of 16, both DC modes, flat and
/// detailed areas.
#[test]
fn nonzero_masks_match_the_plain_loop() {
    let mut seed = 0x9e37_79b9u32;
    for _ in 0..2000 {
        let mut f = [0i32; 64];
        for v in f.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *v = if seed.is_multiple_of(5) {
                (seed % 41) as i32 - 20
            } else {
                0
            };
        }
        let plain = f
            .iter()
            .enumerate()
            .fold(0u64, |m, (k, &v)| m | u64::from(v != 0) << k);
        assert_eq!(nonzero_mask(&f), plain);
    }
    assert_eq!(nonzero_mask(&[0; 64]), 0);
    assert_eq!(nonzero_mask(&[-1; 64]), u64::MAX);
}

#[test]
fn coefficients_reconstruct_to_the_decoded_picture() {
    use encode::{EncodeInput, EncodeOptions, encode};
    for (fourcc, code) in [
        (Fourcc::Shq0, *b"SHQ0"),
        (Fourcc::Shq2, *b"SHQ2"),
        (Fourcc::Shq4, *b"SHQ4"),
        (Fourcc::Shq7, *b"SHQ7"),
        (Fourcc::Shq9, *b"SHQ9"),
    ] {
        for (w, h, short_dc) in [(64usize, 48usize, false), (70, 37, true), (35, 18, false)] {
            let mut seed = 0x9e37_79b9u32 ^ (w * h) as u32;
            let planes: Vec<Plane> = Canvas::crop_dims(fourcc, w, h)
                .into_iter()
                .map(|(pw, ph)| Plane {
                    width: pw,
                    height: ph,
                    data: (0..pw * ph)
                        .map(|i| {
                            seed ^= seed << 13;
                            seed ^= seed >> 17;
                            seed ^= seed << 5;
                            let (x, y) = (i % pw, i / pw);
                            // Flat on the left, detail on the right.
                            if x < pw / 3 {
                                90
                            } else {
                                (x * 7 + y * 3) as u8 ^ (seed as u8 & 31)
                            }
                        })
                        .collect(),
                })
                .collect();
            let payload = encode(
                &EncodeInput {
                    fourcc,
                    width: w,
                    height: h,
                    planes: &planes,
                    precise: None,
                },
                &EncodeOptions {
                    quality: 85,
                    short_dc,
                    ..Default::default()
                },
            );
            let vp = VideoParams {
                fourcc: code,
                width: w as u32,
                height: h as u32,
                field_id: 0,
            };
            let pic = decode(&vp, &payload, &Limits::default()).unwrap();
            let c = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
            let back = reconstruct(&c);
            assert_eq!(back.planes.len(), pic.planes.len());
            for (a, b) in back.planes.iter().zip(&pic.planes) {
                assert_eq!(
                    (a.width, a.height),
                    (b.width, b.height),
                    "{fourcc:?} {w}x{h}"
                );
                assert!(a.data == b.data, "{fourcc:?} {w}x{h} short_dc {short_dc}");
            }
            // At half size: what the half-size decode gives.
            let half = decode_half(&vp, &payload, &Limits::default()).unwrap();
            let small = reconstruct_half(&c);
            assert_eq!((small.width, small.height), (half.width, half.height));
            for (a, b) in small.planes.iter().zip(&half.planes) {
                assert_eq!((a.width, a.height), (b.width, b.height), "half {fourcc:?}");
                assert!(a.data == b.data, "half {fourcc:?} {w}x{h}");
            }
        }
    }
}

/// A picture above 8 bits, coded: flat stripes an eighth of a step apart on the left, a ramp
/// with grain on the right. With `short_dc` its 8-bit rounding instead, coded so.
pub(super) fn coded_deep(
    fourcc: Fourcc,
    w: usize,
    h: usize,
    short_dc: bool,
) -> (VideoParams, Vec<u8>) {
    use encode::{EncodeInput, EncodeOptions, encode};
    let mut seed = 0x9e37_79b9u32 ^ (w * h) as u32;
    let deep: Vec<Plane16> = fourcc
        .plane_sizes(w, h)
        .into_iter()
        .map(|(pw, ph)| Plane16 {
            width: pw,
            height: ph,
            data: (0..pw * ph)
                .map(|i| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    let (x, y) = (i % pw, i / pw);
                    let eighths = if x < pw / 2 {
                        800 + (x / 16 + y / 16) % 16
                    } else {
                        400 + x % 512 + (y % 64) * 8 + (seed % 128) as usize
                    };
                    (eighths as u16) << 5
                })
                .collect(),
        })
        .collect();
    let planes: Vec<Plane> = deep.iter().map(Plane16::to_8bit).collect();
    let payload = encode(
        &EncodeInput {
            fourcc,
            width: w,
            height: h,
            planes: &planes,
            precise: (!short_dc).then_some(&deep[..]),
        },
        &EncodeOptions {
            quality: 85,
            short_dc,
            ..Default::default()
        },
    );
    let vp = VideoParams {
        fourcc: fourcc.bytes(),
        width: w as u32,
        height: h as u32,
        field_id: 0,
    };
    (vp, payload)
}

/// Coefficients keep what a sample has above 8 bits, in flat blocks too: asked for in 16
/// bits they reconstruct to what `decode_precise` gives, in 8 to what `decode` gives. Every
/// layout, odd sizes, both DC modes, and a picture made in bands.
#[test]
fn coefficients_reconstruct_in_16_bits_too() {
    use crate::picture::Depth;
    let layouts = [
        Fourcc::Shq0,
        Fourcc::Shq2,
        Fourcc::Shq4,
        Fourcc::Shq7,
        Fourcc::Shq9,
    ];
    let mut cases = vec![(Fourcc::Shq2, 2064usize, 1040usize, false)];
    for l in layouts {
        cases.extend([(l, 64, 48, false), (l, 70, 37, true), (l, 35, 18, false)]);
    }
    for (fourcc, w, h, short_dc) in cases {
        let what = format!("{fourcc:?} {w}x{h} short_dc {short_dc}");
        let (vp, payload) = coded_deep(fourcc, w, h, short_dc);
        let limits = Limits::default();
        let mut c = decode_coefficients(&vp, &payload, &limits).unwrap();
        assert_eq!(c.depth, Depth::Eight, "unless asked");
        assert_eq!(c.bits, if short_dc { 8 } else { 16 }, "as the payload says");
        let eight = reconstruct(&c);
        assert!(eight.precise.is_none());
        assert_eq!(eight.high_precision, !short_dc);
        let plain = decode(&vp, &payload, &limits).unwrap();
        assert!(eight.planes == plain.planes, "{what}: 8 bits");

        c.depth = Depth::Sixteen;
        let deep = reconstruct(&c);
        let want = decode_precise(&vp, &payload, &limits).unwrap();
        assert!(deep.planes == want.planes, "{what}: 8 bits beside 16");
        assert!(deep.precise == want.precise, "{what}: 16 bits");
        if !short_dc {
            // The first stripe, and the next where it is whole blocks, exactly.
            let y = &deep.precise.as_ref().unwrap()[0].data;
            assert_eq!(y[..16], [800 << 5; 16], "{what}");
            assert!(w < 64 || y[16..24] == [801 << 5; 8], "{what}");
        }
    }
}

/// A half-size decode is close to the full decode averaged over 2 × 2 squares, for
/// every layout, odd sizes, and one or several threads.
/// Canvases taken from the pool aren't zeroed: every sample must be written. Decoded
/// once over buffers holding one pattern and once over another, a picture (every
/// layout, odd sizes, fraction bits, AC masks, one and four threads, half size)
/// comes out the same.
#[test]
fn every_sample_is_written_over_reused_buffers() {
    use crate::color::{AlphaMode, ColorConfig, rgba_to_planes};
    use crate::shq::encode::{EncodeInput, EncodeOptions, encode};
    for (fourcc, name, w, h) in [
        (Fourcc::Shq2, *b"SHQ2", 333usize, 179usize),
        (Fourcc::Shq0, *b"SHQ0", 321, 183),
        (Fourcc::Shq7, *b"SHQ7", 257, 145),
        (Fourcc::Shq4, *b"SHQ4", 201, 121),
        (Fourcc::Shq9, *b"SHQ9", 199, 97),
        // Widths a multiple of 16: the canvas's planes are the picture's (no copy).
        (Fourcc::Shq2, *b"SHQ2", 320, 184),
        (Fourcc::Shq7, *b"SHQ7", 256, 136),
        (Fourcc::Shq0, *b"SHQ0", 160, 90),
    ] {
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                let v = |f: f32| (128.0 + 100.0 * f.sin()) as u8;
                // A flat band too, so skipped and DC-only blocks occur.
                if y < 40.0 {
                    [60, 60, 60, 255]
                } else {
                    [v(x / 9.0), v(y / 7.0), v((x + y) / 13.0), v(x / 31.0)]
                }
            })
            .collect();
        let planes = rgba_to_planes(
            &rgba,
            w,
            h,
            w * 4,
            fourcc,
            AlphaMode::Straight,
            &ColorConfig::default(),
        );
        let bytes = encode(
            &EncodeInput {
                fourcc,
                width: w,
                height: h,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 70,
                ..Default::default()
            },
        );
        let p = VideoParams {
            fourcc: name,
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        let decode_all = |fill: u8| {
            scratch::BYTES.poison(fill, 24, 1 << 20);
            scratch::WORDS.poison(u16::from(fill) * 257, 8, 1 << 20);
            let mut out = Vec::new();
            for workers in [1, 4] {
                force_workers(workers);
                let pic = decode_precise(&p, &bytes, &Limits::default()).unwrap();
                let (masked, masks) = decode_with_ac_mask(&p, &bytes, &Limits::default()).unwrap();
                let half = decode_half(&p, &bytes, &Limits::default()).unwrap();
                let coefs = decode_coefficients(&p, &bytes, &Limits::default()).unwrap();
                let small = reconstruct_half(&coefs);
                out.push((
                    pic.planes,
                    pic.precise,
                    masked.planes,
                    masks,
                    half.planes,
                    small.planes,
                ));
            }
            force_workers(0);
            out
        };
        assert!(
            decode_all(0x5a) == decode_all(0xa5),
            "{name:?}: a sample left unwritten"
        );
    }
}

#[test]
fn half_size_decoding_is_the_full_picture_averaged() {
    use crate::color::{AlphaMode, ColorConfig, rgba_to_planes};
    use crate::shq::encode::{EncodeInput, EncodeOptions, encode};
    for (fourcc, name, w, h) in [
        (Fourcc::Shq2, *b"SHQ2", 640usize, 360usize),
        (Fourcc::Shq2, *b"SHQ2", 333, 179),
        (Fourcc::Shq0, *b"SHQ0", 320, 182),
        (Fourcc::Shq7, *b"SHQ7", 256, 144),
        (Fourcc::Shq4, *b"SHQ4", 200, 120),
    ] {
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                let v = |f: f32| (128.0 + 100.0 * f.sin()) as u8;
                [v(x / 9.0), v(y / 7.0), v((x + y) / 13.0), v(x / 31.0)]
            })
            .collect();
        let planes = rgba_to_planes(
            &rgba,
            w,
            h,
            w * 4,
            fourcc,
            AlphaMode::Straight,
            &ColorConfig::default(),
        );
        let bytes = encode(
            &EncodeInput {
                fourcc,
                width: w,
                height: h,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 90,
                ..Default::default()
            },
        );
        let p = VideoParams {
            fourcc: name,
            width: w as u32,
            height: h as u32,
            field_id: 0,
        };
        for workers in [1, 4] {
            force_workers(workers);
            let full = decode(&p, &bytes, &Limits::default()).unwrap();
            let half = decode_half(&p, &bytes, &Limits::default()).unwrap();
            force_workers(0);
            assert_eq!((half.width, half.height), (w.div_ceil(2), h.div_ceil(2)));
            assert_eq!(half.planes.len(), full.planes.len());
            for (f, hp) in full.planes.iter().zip(&half.planes) {
                assert_eq!(
                    (hp.width, hp.height),
                    (f.width.div_ceil(2), f.height.div_ceil(2)),
                    "{name:?}"
                );
                let (mut sum, mut worst, mut n) = (0u64, 0u32, 0u64);
                for y in 0..f.height / 2 {
                    for x in 0..f.width / 2 {
                        let at = |dx, dy| f.data[(2 * y + dy) * f.width + 2 * x + dx] as u32;
                        let avg = (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1) + 2) / 4;
                        let d = avg.abs_diff(hp.data[y * hp.width + x] as u32);
                        sum += d as u64;
                        worst = worst.max(d);
                        n += 1;
                    }
                }
                let mean = sum as f64 / n as f64;
                assert!(
                    mean < 1.5 && worst < 24,
                    "{name:?} {w}x{h}: mean {mean:.2}, worst {worst}"
                );
            }
        }
    }
}

/// Two legacy 4:2:0 fields of odd height weave to the picture's plane sizes (
/// the chroma planes had a row more than `plane_sizes` says).
#[test]
fn two_legacy_420_fields_of_odd_height_weave_to_the_pictures_size() {
    let (w, fh) = (16, 9);
    let field = |v: u8| {
        let planes: Vec<Plane> = Fourcc::Shq0
            .plane_sizes(w, fh)
            .into_iter()
            .map(|(pw, ph)| Plane {
                width: pw,
                height: ph,
                data: vec![v; pw * ph],
            })
            .collect();
        let inp = encode::EncodeInput {
            fourcc: Fourcc::Shq0,
            width: w,
            height: fh,
            planes: &planes,
            precise: None,
        };
        let opt = encode::EncodeOptions {
            quality: 80,
            new_format: false,
            ..Default::default()
        };
        encode::encode(&inp, &opt)
    };
    let (a, b) = (field(60), field(180));
    // Two fields in one payload (§3.11.2): the first's slices, then the second's.
    let first = &a[4..a.len() - 4];
    let offset = 4 + first.len();
    let mut payload = vec![80u8];
    payload.extend_from_slice(&(offset as u32).to_le_bytes()[..3]);
    payload.extend_from_slice(first);
    payload.extend_from_slice(&b[4..]);
    let p = VideoParams {
        fourcc: *b"SHQ0",
        width: w as u32,
        height: 2 * fh as u32,
        field_id: 0,
    };
    let pic = decode(&p, &payload, &Limits::default()).expect("two fields");
    let want = Fourcc::Shq0.plane_sizes(w, 2 * fh);
    assert_eq!(pic.planes.len(), want.len());
    for (pl, (pw, ph)) in pic.planes.iter().zip(want) {
        assert_eq!((pl.width, pl.height, pl.data.len()), (pw, ph, pw * ph));
    }
}

#[test]
fn short_two_field_legacy_payloads_are_errors_not_panics() {
    let p = VideoParams {
        fourcc: *b"SHQ2",
        width: 16,
        height: 16,
        field_id: 0,
    };
    // Legacy Q80, field offset 16 in an 8-byte payload: two fields claimed, no room.
    for len in 4..12 {
        let mut payload = vec![80u8, 16, 0, 0];
        payload.resize(len, 0);
        let r = std::panic::catch_unwind(|| decode(&p, &payload, &Limits::default()));
        assert!(matches!(r, Ok(Err(_))), "len {len}: {r:?}");
    }
}
