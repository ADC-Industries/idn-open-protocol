//! Video above 8 bits through the decoders: kept at 16 bits a sample where that was asked
//! for, rounded to 8 where it wasn't, the same samples from software and from the GPU.

use super::*;
use ff::AVPixelFormat::{self, *};
use idn_open_protocol::color::{Primaries, Transfer};
use idn_open_protocol::shq::Plane16;
use std::collections::BTreeMap;
use std::time::Duration;

type Size = (usize, usize);

/// A planar frame of `format`, its chroma planes of `chroma`, sample (x, r) of plane `i` being
/// `value(i, x, r)`: a byte, or 16 bits for `wide` ones.
fn frame(
    (w, h): Size,
    chroma: Size,
    format: AVPixelFormat,
    wide: bool,
    value: impl Fn(usize, usize, usize) -> usize,
) -> ffi::Frame {
    let f = ffi::Frame::alloc(w, h, format).unwrap();
    for i in 0..3 {
        let (pw, ph) = if i == 0 { (w, h) } else { chroma };
        let (d, stride) = f.plane(i);
        for r in 0..ph {
            for x in 0..pw {
                let v = value(i, x, r);
                // SAFETY: sample (x, r) of plane i, inside the frame allocated for this format
                // and size.
                unsafe {
                    if wide {
                        let at = d.add(r * stride + 2 * x);
                        std::ptr::copy_nonoverlapping((v as u16).to_le_bytes().as_ptr(), at, 2);
                    } else {
                        *d.add(r * stride + x) = v as u8;
                    }
                }
            }
        }
    }
    f
}

/// What a decoder hands over of `f`.
fn made(f: &ffi::Frame, deep: bool) -> Decoded {
    let scratch = ffi::Frame::new().unwrap();
    ffi::picture_of(f, &scratch, |p| from_ffmpeg_at(p, deep))
        .unwrap()
        .unwrap()
}

/// Software decoders' formats of 10 and 12 bits, asked to keep their depth: every 10-bit code
/// as it was, 4:2:0 and 4:2:2 as they were and 4:4:4 made 4:2:2, the 8-bit planes there by
/// their sizes alone.
#[test]
fn depth_is_kept_where_it_was_asked_for() {
    let (w, h) = (7usize, 5usize);
    for (format, over, wide, tall) in [
        (AV_PIX_FMT_YUV420P10LE, 0, false, false),
        (AV_PIX_FMT_YUV422P10LE, 0, false, true),
        (AV_PIX_FMT_YUV444P10LE, 0, true, true),
        (AV_PIX_FMT_YUV420P12LE, 2, false, false),
        (AV_PIX_FMT_YUV422P12LE, 2, false, true),
        (AV_PIX_FMT_YUV444P12LE, 2, true, true),
    ] {
        let value = |i: usize, x: usize, r: usize| 65 + 301 * i + 5 * x + 7 * r;
        let (cw, ch) = (w.div_ceil(2), if tall { h } else { h.div_ceil(2) });
        let chroma = (if wide { w } else { cw }, ch);
        let f = frame((w, h), chroma, format, true, |i, x, r| {
            value(i, x, r) << over
        });
        let d = made(&f, true);
        let sixteen = d.precise.as_ref().expect("16 bits");
        assert_eq!((d.width, d.height, sixteen.len()), (w, h, 3), "{format:?}");
        for (i, (p, sizes)) in sixteen.iter().zip(&d.planes).enumerate() {
            let size = if i == 0 { (w, h) } else { (cw, ch) };
            assert_eq!((p.width, p.height), size, "{format:?} plane {i}");
            assert_eq!((sizes.width, sizes.height), size, "{format:?} plane {i}");
            assert!(sizes.data.is_empty(), "{format:?}: 8 bits made for nobody");
            assert_eq!(p.data.len(), size.0 * size.1);
            for r in 0..p.height {
                for x in 0..p.width {
                    let want = if wide && i > 0 {
                        let next = (2 * x + 1).min(w - 1);
                        (value(i, 2 * x, r) + value(i, next, r)) * 32
                    } else {
                        value(i, x, r) << 6
                    };
                    assert_eq!(
                        p.data[r * p.width + x] as usize,
                        want,
                        "{format:?} plane {i} ({x}, {r})"
                    );
                }
            }
        }
        // Not asked for: 8 bits, and for 4:2:0 the same picture rounded.
        let eight = made(&f, false);
        assert!(eight.precise.is_none(), "{format:?}");
        if format == AV_PIX_FMT_YUV420P10LE {
            let rounded: Vec<Plane> = sixteen.iter().map(Plane16::to_8bit).collect();
            assert_eq!(eight.planes, rounded);
        }
    }
}

/// An 8-bit picture is handed over the same whether depth was asked for or not.
#[test]
fn eight_bit_pictures_are_the_same_either_way() {
    let (w, h) = (7usize, 5usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for (format, chroma) in [
        (AV_PIX_FMT_YUV420P, (cw, ch)),
        (AV_PIX_FMT_YUVJ420P, (cw, ch)),
        (AV_PIX_FMT_YUV422P, (cw, h)),
        (AV_PIX_FMT_YUV444P, (w, h)),
    ] {
        let f = frame((w, h), chroma, format, false, |i, x, r| {
            20 + 50 * i + 5 * x + 7 * r
        });
        let d = made(&f, true);
        assert!(d.precise.is_none(), "{format:?}");
        assert!(d.planes.iter().all(|p| !p.data.is_empty()), "{format:?}");
        assert_eq!(d, made(&f, false), "{format:?}");
    }
}

/// The transfer and primaries a stream declares go with its picture; what it leaves out, or
/// IDN has no name for, is `None`.
#[test]
fn a_streams_light_is_said() {
    use ff::AVColorPrimaries as P;
    use ff::AVColorTransferCharacteristic as T;
    for (trc, primaries, want) in [
        (
            T::AVCOL_TRC_SMPTE2084,
            P::AVCOL_PRI_BT2020,
            (Some(Transfer::Pq), Some(Primaries::Bt2020)),
        ),
        (
            T::AVCOL_TRC_ARIB_STD_B67,
            P::AVCOL_PRI_BT2020,
            (Some(Transfer::Hlg), Some(Primaries::Bt2020)),
        ),
        (
            T::AVCOL_TRC_BT709,
            P::AVCOL_PRI_BT709,
            (Some(Transfer::Sdr), Some(Primaries::Bt709)),
        ),
        (
            T::AVCOL_TRC_UNSPECIFIED,
            P::AVCOL_PRI_UNSPECIFIED,
            (None, None),
        ),
        (T::AVCOL_TRC_LINEAR, P::AVCOL_PRI_SMPTE170M, (None, None)),
    ] {
        let f = frame((4, 2), (2, 1), AV_PIX_FMT_YUV420P10LE, true, |_, _, _| 512);
        // SAFETY: plain fields of a live frame of ours.
        unsafe {
            (*f.0).color_trc = trc;
            (*f.0).color_primaries = primaries;
        }
        let d = finished(made(&f, true), &f, 77);
        assert_eq!((d.transfer, d.primaries), want, "{trc:?}");
        assert_eq!(d.pts, Some(77));
        assert!(d.precise.is_some(), "the picture itself stays");
    }
}

/// Which of FFmpeg's decoders decode 10 bits, and that this machine's answer is theirs.
#[test]
fn ten_bits_by_the_decoder_opened() {
    for name in ["hevc", "h264", "libdav1d", "libaom-av1", "libgav1"] {
        assert_eq!(ten_bits_of(Some(name)), TenBits::Software, "{name}");
    }
    assert_eq!(ten_bits_of(Some("av1")), TenBits::Gpu);
    assert_eq!(ten_bits_of(Some("libopenh264")), TenBits::No);
    assert_eq!(ten_bits_of(None), TenBits::No);
    let ff = Ffmpeg::probe_decoders(true, || {});
    for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
        // (Software alone: a decoder that needs a GPU doesn't count.)
        assert_eq!(
            ff.decodes_ten_bits(codec),
            ff.decoders.contains(&codec) && ten_bits(codec) == TenBits::Software,
            "{codec:?}"
        );
    }
}

/// An access unit and its picture's number.
struct Unit {
    data: Vec<u8>,
    keyframe: bool,
    pts: i64,
}

const SIZE: Size = (640, 368);

/// Luma of picture `n`, a ramp of 10-bit codes finer than 8 bits have, moving.
fn luma(n: i64, x: usize) -> u16 {
    ((64 + x + 4 * n as usize) as u16) << 6
}

/// Eight pictures as 10-bit video of `codec` by this machine's own encoder; `None` (said)
/// where there is none.
fn ten_bit_video(ff: &Ffmpeg, codec: Codec) -> Option<Vec<Unit>> {
    let skip = |why: String| idn_common::testing::skip("gpu-encoder", why);
    if !ff.encodes_ten_bits(codec) {
        skip(format!("no encoder of 10-bit {} here", codec.name()));
        return None;
    }
    let (w, h) = SIZE;
    let cfg = EncoderConfig {
        codec,
        width: w,
        height: h,
        bitrate: 20_000_000,
        color: idn_open_protocol::color::ColorConfig {
            matrix: idn_open_protocol::color::Matrix::Bt2020,
            transfer: Transfer::Pq,
            primaries: Primaries::Bt2020,
            ..Default::default()
        },
        depth: idn_open_protocol::picture::Depth::Sixteen,
        ..Default::default()
    };
    let mut enc = match EncoderFactory::open(ff, &cfg) {
        Ok(e) => e,
        Err(e) => {
            skip(format!("10-bit {}: {e}", codec.name()));
            return None;
        }
    };
    let plane = |width: usize, data: Vec<u16>| Plane16 {
        width,
        height: h,
        data,
    };
    let mut units = Vec::new();
    for n in 0..8i64 {
        let planes = [
            plane(w, (0..w * h).map(|i| luma(n, i % w)).collect()),
            plane(w / 2, vec![500 << 6; w / 2 * h]),
            plane(w / 2, vec![530 << 6; w / 2 * h]),
        ];
        for e in enc.encode16(&planes, n, n == 0).unwrap() {
            let data = if e.keyframe && codec != Codec::Av1 {
                let hevc = codec == Codec::Hevc;
                idn_open_protocol::hx::with_parameter_sets(&e.data, &e.extra, hevc)
            } else {
                e.data
            };
            units.push(Unit {
                data,
                keyframe: e.keyframe,
                pts: e.pts.unwrap_or(n),
            });
        }
    }
    assert!(!units.is_empty(), "{codec:?}: nothing encoded");
    Some(units)
}

/// Every picture `dec` gives of `units`, by its number, as `take` has it.
fn pictures<T>(
    dec: &mut Box<dyn VideoDecoder>,
    units: &[Unit],
    mut take: impl FnMut(&mut Box<dyn VideoDecoder>, Decoded) -> T,
) -> BTreeMap<i64, T> {
    let (tx, woken) = std::sync::mpsc::channel();
    dec.wake_by(Arc::new(move || {
        let _ = tx.send(());
    }));
    let mut got = BTreeMap::new();
    for u in units {
        if let Some(d) = dec.decode(&u.data, u.keyframe, u.pts).unwrap() {
            got.insert(d.pts.unwrap(), take(dec, d));
        }
    }
    while got.len() < units.len() {
        match dec.poll().unwrap() {
            Some(d) => {
                got.insert(d.pts.unwrap(), take(dec, d));
            }
            None if woken.recv_timeout(Duration::from_secs(2)).is_err() => break,
            None => {}
        }
    }
    got
}

/// 10-bit video decoded in software: the source's picture with more steps than 8 bits have;
/// and not asked for, that picture rounded.
#[test]
fn ten_bit_video_is_decoded_in_software() {
    let ff = Ffmpeg::probe();
    for codec in [Codec::Hevc, Codec::Av1] {
        let Some(units) = ten_bit_video(&ff, codec) else {
            continue;
        };
        if ten_bits(codec) != TenBits::Software {
            idn_common::testing::skip("ffmpeg", format!("no software for {}", codec.name()));
            continue;
        }
        let mut dec = ff.open_software(codec).unwrap();
        assert!(dec.keep_depth(true));
        let deep = pictures(&mut dec, &units, |_, d| d.precise.expect("16 bits"));
        assert_eq!(deep.len(), units.len(), "{codec:?}");
        for (n, planes) in &deep {
            let y = &planes[0];
            assert_eq!((y.width, y.height), SIZE);
            let off: u64 = y
                .data
                .iter()
                .enumerate()
                .map(|(i, v)| u64::from(v.abs_diff(luma(*n, i % y.width))))
                .sum();
            let codes = off as f64 / y.data.len() as f64 / 64.0;
            assert!(codes < 4.0, "{codec:?} picture {n}: {codes:.2} codes off");
            let steps: std::collections::BTreeSet<u16> = y.data.iter().copied().collect();
            assert!(steps.len() > 300, "{codec:?}: {} steps", steps.len());
        }
        let mut dec = ff.open_software(codec).unwrap();
        let eight = pictures(&mut dec, &units, |_, d| {
            assert!(d.precise.is_none());
            d.planes
        });
        assert_eq!(eight.len(), units.len(), "{codec:?}");
        for (n, planes) in eight {
            let rounded: Vec<Plane> = deep[&n].iter().map(Plane16::to_8bit).collect();
            assert!(planes == rounded, "{codec:?} picture {n} in 8 bits");
        }
    }
}

/// The GPU's decoder gives the samples software gives, to the bit, at both depths: kept on
/// the application's GPU, or through memory where its driver doesn't take the surfaces.
#[cfg(all(feature = "gpu", target_os = "linux"))]
#[test]
fn ten_bit_video_is_the_same_from_the_gpu() {
    use idn_open_protocol::gpu::{ReadBuffers, open_device};
    let Some(hand) = open_device("10-bit decode test", false) else {
        idn_common::testing::skip("gpu", "no GPU here");
        return;
    };
    let ff = Ffmpeg::probe();
    for codec in [Codec::Hevc, Codec::Av1] {
        let Some(units) = ten_bit_video(&ff, codec) else {
            continue;
        };
        if ten_bits(codec) != TenBits::Software {
            idn_common::testing::skip("ffmpeg", format!("no software for {}", codec.name()));
            continue;
        }
        let mut dec = ff.open_software(codec).unwrap();
        dec.keep_depth(true);
        let want = pictures(&mut dec, &units, |_, d| {
            let said = (d.full_range, d.matrix, d.transfer, d.primaries);
            (d.precise.expect("16 bits"), said)
        });
        let kept = ReadBuffers::default();
        let on_the_gpu = ff.with_decoder(DecoderChoice::Gpu);
        for deep in [true, false] {
            let mut dec = on_the_gpu.open_gpu(codec, &hand).unwrap();
            dec.keep_depth(deep);
            let mut on_gpu = 0;
            // (8 bits as `v << 8`.)
            let got = pictures(&mut dec, &units, |dec, d| {
                let said = (d.full_range, d.matrix, d.transfer, d.primaries);
                let planes: Vec<Vec<u16>> = match (dec.take_gpu(), d.precise) {
                    (Some(g), _) => {
                        on_gpu += 1;
                        assert_eq!(g.desc.depth == Depth::Sixteen, deep);
                        assert!(d.planes.iter().all(|p| p.data.is_empty()));
                        g.read_planes16_kept(&hand, &kept).unwrap()
                    }
                    (None, Some(p)) => {
                        assert!(deep);
                        p.into_iter().map(|p| p.data).collect()
                    }
                    (None, None) => {
                        assert!(!deep);
                        d.planes
                            .iter()
                            .map(|p| p.data.iter().map(|&v| u16::from(v) << 8).collect())
                            .collect()
                    }
                };
                (planes, said)
            });
            assert_eq!(got.len(), want.len(), "{codec:?}, 16 bits {deep}");
            for (n, (planes, said)) in got {
                let (sixteen, by_software) = &want[&n];
                assert_eq!(said, *by_software, "{codec:?} picture {n}");
                for (k, (a, b)) in planes.iter().zip(sixteen).enumerate() {
                    let same = if deep {
                        *a == b.data
                    } else {
                        let eight = b.to_8bit().data;
                        a.len() == eight.len()
                            && a.iter().zip(&eight).all(|(a, &b)| *a == u16::from(b) << 8)
                    };
                    assert!(same, "{codec:?} picture {n}, 16 bits {deep}: plane {k}");
                }
            }
            if on_gpu == 0 {
                let why = format!("10-bit {}: pictures not kept on the GPU", codec.name());
                idn_common::testing::skip("gpu-feature", why);
            }
        }
    }
}
