use super::*;
use crate::color::linear::{Space, from_light, picture_in};
use crate::color::tests::hdr_test_configs;
use crate::color::transfer::pq_inverse_eotf;
use crate::color::{AlphaMode, Matrix};

/// This machine's GPU (not a software one), or none: the tests then skip.
fn gpu() -> Option<GpuHandIn> {
    let g = open_device("deep picture test", false);
    if g.is_none() {
        idn_common::testing::skip("gpu", "no GPU here");
    }
    g
}

const PQ: ColorConfig = ColorConfig {
    matrix: Matrix::Bt2020,
    limited: true,
    wire_alpha: AlphaMode::Straight,
    transfer: Transfer::Pq,
    primaries: Primaries::Bt2020,
    sdr_white_nits: 203.0,
};

/// A level (of 255, with a fraction) in 16 bits.
fn word(level: f64) -> u16 {
    (level * 256.0).round().clamp(0.0, 65535.0) as u16
}

/// A grey picture with full chroma: `level` at each pixel.
fn grey(w: usize, h: usize, level: impl Fn(usize, usize) -> f64) -> Vec<Plane16> {
    let plane = |data| Plane16 {
        width: w,
        height: h,
        data,
    };
    vec![
        plane((0..w * h).map(|i| word(level(i % w, i / w))).collect()),
        plane(vec![128 << 8; w * h]),
        plane(vec![128 << 8; w * h]),
    ]
}

/// `planes` in a buffer on `g` as a slot has them.
fn upload(g: &GpuHandIn, planes: &[Plane16]) -> GpuPicture {
    let sizes: Vec<(u32, u32)> = planes
        .iter()
        .map(|p| (p.width as u32, p.height as u32))
        .collect();
    let (at, bytes) = slot_layout(&sizes, Depth::Sixteen);
    let mut data = vec![0u8; bytes as usize];
    for (p, a) in planes.iter().zip(&at) {
        for (i, v) in p.data.iter().enumerate() {
            let (x, y) = (i % p.width, i / p.width);
            let o = a.offset as usize + y * a.row_bytes as usize + 2 * x;
            data[o..o + 2].copy_from_slice(&v.to_le_bytes());
        }
    }
    let buffer = g.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("deep picture test"),
        size: bytes,
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    g.queue.write_buffer(&buffer, 0, &data);
    let mut picture = GpuPicture::eight(std::sync::Arc::new(buffer), at);
    picture.desc.depth = Depth::Sixteen;
    picture.desc.bits = 10;
    picture
}

/// A result's pixels, each the word it is.
fn pixels(g: &GpuHandIn, made: &GpuPicture) -> Vec<u32> {
    made.read_planes(g).expect("read back")[0]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

/// A pixel's three colours of 10 bits.
fn tens(v: u32) -> [u32; 3] {
    [v & 1023, (v >> 10) & 1023, (v >> 20) & 1023]
}

/// What each pixel should be, 0 to 1, by the reference sums in `f64`: `smooth` with the
/// chroma interpolated.
fn exact(planes: &[Plane16], layout: Fourcc, cfg: &ColorConfig, smooth: bool) -> Vec<[f64; 3]> {
    let (w, h) = (planes[0].width as u32, planes[0].height as u32);
    let desc = PictureDesc::sixteen(layout, w, h, 10).with_color(*cfg);
    let words: Vec<Vec<u16>> = planes.iter().map(|p| p.data.clone()).collect();
    let screen = Space {
        primaries: Primaries::Bt709,
        hdr: false,
    };
    let light = picture_in(&desc, &words, screen, Shoulder::default(), smooth);
    light
        .into_iter()
        .map(|[r, g, b, _]| {
            if cfg.transfer == Transfer::Sdr {
                return from_light([r, g, b], Transfer::Sdr, 1.0).map(|v| v.clamp(0.0, 1.0));
            }
            [r, g, b].map(|l| {
                if l <= 0.0031308 {
                    12.92 * l
                } else {
                    1.055 * l.powf(1.0 / 2.4) - 0.055
                }
            })
        })
        .collect()
}

/// The numbers the shader is given for a BT.2020 PQ picture, worked out by hand (no GPU
/// needed).
#[test]
fn the_shader_is_given_what_it_needs() {
    let plane = |offset, width, height| PlaneAt {
        offset,
        row_bytes: 256,
        width,
        height,
    };
    let planes = [plane(0, 9, 4), plane(1024, 5, 2), plane(1536, 5, 2)];
    let shoulder = Shoulder {
        knee: 0.5,
        peak: 4.0,
    };
    let bytes = job(&planes, Depth::Sixteen, (9, 4), &PQ, shoulder, Out::Rgb10);
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect();
    assert_eq!(words.len(), 32);
    assert_eq!(
        words[..20],
        [
            0, 1024, 1536, 64, 256, 256, 256, 5, 9, 4, 2, 2, 2, 1, 2, 2, 1, 0, 0, 0
        ]
    );
    let floats: Vec<f32> = words[20..].iter().map(|w| f32::from_bits(*w)).collect();
    assert!((floats[0] - 1.0 / 219.0).abs() < 1e-8);
    assert_eq!(floats[1], 16.0);
    assert_eq!(floats[6..10], [203.0, 0.0, 0.5, 4.0]);
    // SDR in 8 bits, for planes: no transfer, no other primaries, a byte a sample.
    let sdr = ColorConfig::default();
    let bytes = job(
        &planes,
        Depth::Eight,
        (9, 4),
        &sdr,
        Shoulder::default(),
        Out::Rgba8,
    );
    let word = |k: usize| u32::from_le_bytes([0, 1, 2, 3].map(|b| bytes[4 * k + b]));
    assert_eq!([13, 14, 15, 16].map(word), [0, 0, 1, 0]);
}

/// The shader against the reference sums: PQ and HLG in every configuration, and SDR; 4:2:2
/// and 4:2:0, odd sizes; 10 bits for a screen and dithered 8.
#[test]
fn sixteen_bits_come_out_as_the_exact_sums() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let mut configs = hdr_test_configs();
    configs.push(ColorConfig::default());
    configs.push(ColorConfig {
        matrix: Matrix::Bt601,
        limited: false,
        ..Default::default()
    });
    for cfg in &configs {
        for (w, h, layout) in [(130usize, 9usize, Fourcc::Shq2), (67, 7, Fourcc::Shq0)] {
            let sizes = PictureDesc::eight(layout, w as u32, h as u32).plane_sizes();
            // Dark to a little above the middle, the chroma near none, each with fractions.
            let planes: Vec<Plane16> = sizes
                .iter()
                .enumerate()
                .map(|(k, &(pw, ph))| Plane16 {
                    width: pw as usize,
                    height: ph as usize,
                    data: (0..pw * ph)
                        .map(|i| match k {
                            0 => 0x1800 + (i * 37 % 0x7000) as u16,
                            _ => 0x7800 + (i * (31 + 6 * k as u32) % 0x1000) as u16,
                        })
                        .collect(),
                })
                .collect();
            let picture = upload(&g, &planes);
            let (pw, ph) = (w as u32, h as u32);
            let made = t.rgb10(&g, &picture, pw, ph, cfg).expect("made");
            let got = pixels(&g, &made);
            assert_eq!(got.len(), w * h);
            for (k, (v, want)) in got
                .iter()
                .zip(exact(&planes, layout, cfg, true))
                .enumerate()
            {
                assert_eq!(v >> 30, 3, "opaque");
                for (a, b) in tens(*v).into_iter().zip(want) {
                    let apart = (f64::from(a) - b * 1023.0).abs();
                    assert!(apart < 3.0, "{cfg:?} pixel {k}: {a}, not {}", b * 1023.0);
                }
            }
            if cfg.transfer == Transfer::Sdr {
                assert!(t.tone_map(&g, &picture, pw, ph, cfg).is_err());
                continue;
            }
            let made = t.tone_map(&g, &picture, pw, ph, cfg).expect("made");
            let want = exact(&planes, layout, cfg, false);
            for (k, (v, want)) in pixels(&g, &made).iter().zip(want).enumerate() {
                let [r, g, b, a] = v.to_le_bytes();
                assert_eq!(a, 255);
                for (a, b) in [r, g, b].into_iter().zip(want) {
                    let apart = (f64::from(a) - b * 255.0).abs();
                    assert!(apart < 1.5, "{cfg:?} pixel {k}: {a}, not {}", b * 255.0);
                }
            }
        }
    }
}

/// A slow PQ ramp has more steps from 16 bits than from the same ramp in 8, and the SDR white
/// is white, no more and no less.
#[test]
fn a_ramp_keeps_its_steps_and_white_is_white() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let (w, h) = (1024usize, 2usize);
    let ramp = |x: usize, _: usize| 80.0 + 20.0 * x as f64 / 1023.0;
    let mut steps = |level: &dyn Fn(usize, usize) -> f64| {
        let picture = upload(&g, &grey(w, h, level));
        let made = t
            .rgb10(&g, &picture, w as u32, h as u32, &PQ)
            .expect("made");
        let row: Vec<u32> = pixels(&g, &made)[..w].iter().map(|v| tens(*v)[1]).collect();
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "it rises");
        let mut row = row;
        row.dedup();
        row.len()
    };
    let deep = steps(&ramp);
    let eight = steps(&|x, y| ramp(x, y).round());
    assert_eq!(eight, 21);
    assert!(deep > 3 * eight, "{deep} steps, {eight} from 8 bits");

    // Under the SDR white, at it, and above it.
    let level = |nits: f64| 16.0 + 219.0 * pq_inverse_eotf(nits);
    let levels = [190.0, 203.0, 1000.0].map(level);
    let picture = upload(&g, &grey(3, 1, |x, _| levels[x]));
    let made = t.rgb10(&g, &picture, 3, 1, &PQ).expect("made");
    let got: Vec<[u32; 3]> = pixels(&g, &made).into_iter().map(tens).collect();
    assert!(got[0][1] < 1000, "{got:?}");
    assert!(got[1].iter().all(|&v| v >= 1022), "{got:?}");
    assert_eq!(got[2], [1023; 3]);
}

/// In 8 bits a flat area between two steps is some of both, its mean where it should be and
/// every pixel still grey.
#[test]
fn between_two_steps_is_dithered() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let mut mixed = 0;
    for k in 0..16 {
        let planes = grey(16, 16, |_, _| 90.0 + f64::from(k) / 16.0);
        let want = exact(&planes, Fourcc::Shq4, &PQ, false)[0][1] * 255.0;
        let made = t
            .tone_map(&g, &upload(&g, &planes), 16, 16, &PQ)
            .expect("made");
        let got: Vec<[u8; 4]> = pixels(&g, &made).iter().map(|v| v.to_le_bytes()).collect();
        for [r, g, b, _] in &got {
            assert!(r.abs_diff(*g) <= 1 && b.abs_diff(*g) <= 1, "grey");
        }
        let mean = got.iter().map(|p| f64::from(p[1])).sum::<f64>() / 256.0;
        assert!((mean - want).abs() < 0.3, "{mean}, not {want}");
        mixed += usize::from(got.iter().any(|p| p[1] != got[0][1]));
    }
    assert!(mixed > 4, "only {mixed} of 16 levels were mixed");
}

/// Planes from memory come out as the same planes on the GPU do, sizes changing, and an
/// 8-bit picture between them as it did before them.
#[test]
fn planes_from_memory_are_the_same_and_eight_bits_unmoved() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let eight = crate::color::tests::hdr_test_picture(64, 16, 32, 16);
    let mut before = None;
    for (w, h) in [(33usize, 5usize), (64, 16), (7, 3)] {
        let shown = t.tone_map_planes(&g, &eight, 64, 16, &PQ).expect("8 bits");
        let shown = pixels(&g, &shown);
        assert!(*before.get_or_insert_with(|| shown.clone()) == shown);
        let planes = grey(w, h, |x, y| 40.0 + x as f64 * 1.3 + y as f64 * 0.4);
        let (pw, ph) = (w as u32, h as u32);
        let memory = t.rgb10_planes(&g, &planes, pw, ph, &PQ).expect("made");
        let there = t
            .rgb10(&g, &upload(&g, &planes), pw, ph, &PQ)
            .expect("made");
        assert!(pixels(&g, &memory) == pixels(&g, &there), "{w}×{h}");
    }
    // Not a whole picture, and samples that don't lie on their own size.
    let planes = grey(8, 2, |_, _| 50.0);
    assert!(t.rgb10_planes(&g, &planes[..2], 8, 2, &PQ).is_err());
    assert!(t.rgb10_planes(&g, &planes, 8, 3, &PQ).is_err());
    let mut odd = upload(&g, &planes);
    odd.planes[1].offset += 1;
    let e = t.rgb10(&g, &odd, 8, 2, &PQ).expect_err("refused");
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
}

/// With a shoulder there is a difference above the SDR white, in 8-bit pictures too; without
/// one all of it is white.
#[test]
fn a_shoulder_leaves_a_difference_above_white() {
    let Some(g) = gpu() else { return };
    let mut t = GpuToneMap::new(&g).expect("the pipeline");
    let level = |nits: f64| (16.0 + 219.0 * pq_inverse_eotf(nits)).round();
    let levels = [300.0, 600.0].map(level);
    let deep = grey(2, 1, |x, _| levels[x]);
    let eight: Vec<Plane> = deep.iter().map(Plane16::to_8bit).collect();
    let shown = |t: &mut GpuToneMap| {
        let a = t.rgb10_planes(&g, &deep, 2, 1, &PQ).expect("made");
        let b = t.tone_map_planes(&g, &eight, 2, 1, &PQ).expect("made");
        let a: Vec<u32> = pixels(&g, &a).into_iter().map(|v| tens(v)[1]).collect();
        let b: Vec<u32> = pixels(&g, &b).iter().map(|v| (v >> 8) & 255).collect();
        (a, b)
    };
    assert_eq!(shown(&mut t), (vec![1023; 2], vec![255; 2]));
    t.set_shoulder(Shoulder {
        knee: 0.5,
        ..Default::default()
    });
    let (a, b) = shown(&mut t);
    assert!(a[0] < a[1] && a[1] < 1023, "{a:?}");
    assert!(b[0] < b[1] && b[1] < 255, "{b:?}");
}
