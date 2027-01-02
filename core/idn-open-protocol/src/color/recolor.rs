//! Pictures in another matrix or range made BT.709 limited (what a program, an encoder and
//! a virtual camera say theirs are), on the Y'CbCr samples: one 3×3 matrix and offsets in
//! 16.16 fixed point, with no trip through R'G'B' (two whole-picture conversions, and two
//! roundings). The GPU's shader ([`crate::gpu::GpuRecolor`]) takes the same [`terms`] and
//! does the same integer arithmetic, so a picture gives the same samples either way.

use super::Matrix;

/// From one colour description to BT.709 limited, 16.16 fixed point: Y = (`y`·Y + `add` +
/// `m[0]`·u + `m[1]`·v) rounded, Cb and Cr = 128 + the same of `m[2..4]` and `m[4..6]`,
/// u and v being Cb and Cr less 128. Everything fits 32 bits for 8-bit samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct Terms {
    /// Luma's own gain.
    pub y: i32,
    /// Its offset (black's level moved).
    pub add: i32,
    /// Chroma into luma, Cb and Cr.
    pub m: [i32; 6],
}

/// The terms from `matrix`, `limited` range or full, to BT.709 limited.
#[doc(hidden)]
pub fn terms(matrix: Matrix, limited: bool) -> Terms {
    terms_to(matrix, limited, Matrix::Bt709)
}

/// [`terms`] to `to`'s matrix, limited range.
pub(super) fn terms_to(matrix: Matrix, limited: bool, to: Matrix) -> Terms {
    // Y'PbPr to R'G'B' by `matrix`, then back by `to`: the columns for Pb and Pr (luma
    // stays luma: grey is grey in every matrix).
    let to_rgb = |(kr, kb): (f64, f64), [y, pb, pr]: [f64; 3]| {
        let r = y + 2.0 * (1.0 - kr) * pr;
        let b = y + 2.0 * (1.0 - kb) * pb;
        [r, (y - kr * r - kb * b) / (1.0 - kr - kb), b]
    };
    let from_rgb = |(kr, kb): (f64, f64), [r, g, b]: [f64; 3]| {
        let y = kr * r + (1.0 - kr - kb) * g + kb * b;
        [
            y,
            (b - y) / (2.0 * (1.0 - kb)),
            (r - y) / (2.0 * (1.0 - kr)),
        ]
    };
    let col = |unit: [f64; 3]| {
        if matrix == to {
            return unit;
        }
        from_rgb(to.kr_kb(), to_rgb(matrix.kr_kb(), unit))
    };
    let (pb, pr) = (col([0.0, 1.0, 0.0]), col([0.0, 0.0, 1.0]));
    let f = |x: f64| (x * 65536.0).round() as i32;
    // Levels a unit takes: luma's 219 steps and chroma's 224 in limited range, 255 in full.
    let (y_in, c_in, black) = if limited {
        (219.0, 224.0, 16.0)
    } else {
        (255.0, 255.0, 0.0)
    };
    let gain = 219.0 / y_in;
    Terms {
        y: f(gain),
        add: f(16.0 - black * gain),
        m: [
            f(pb[0] * 219.0 / c_in),
            f(pr[0] * 219.0 / c_in),
            f(pb[1] * 224.0 / c_in),
            f(pr[1] * 224.0 / c_in),
            f(pb[2] * 224.0 / c_in),
            f(pr[2] * 224.0 / c_in),
        ],
    }
}

/// 8-bit planes (`width` the luma's) converted in place by `t`, clamped to the limited
/// range as R'G'B' clipped to 0–255 would be for colours inside both gamuts. The chroma's
/// layout is read off its planes, `chroma_width` wide: 4:4:4, 4:2:2 or 4:2:0; each luma
/// sample takes the chroma sample it lies on.
#[doc(hidden)]
pub fn planes(
    y: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
    chroma_width: usize,
    t: &Terms,
) {
    if width == 0 || chroma_width == 0 {
        return;
    }
    let across = if chroma_width == width { 1 } else { 2 };
    let rows = y.len() / width;
    let chroma_rows = (cb.len() / chroma_width).min(cr.len() / chroma_width);
    let down = if chroma_rows < rows { 2 } else { 1 };
    let round16 = |x: i32| (x + (1 << 15)) >> 16;
    let m = t.m;
    let chroma = cb
        .chunks_exact_mut(chroma_width)
        .zip(cr.chunks_exact_mut(chroma_width));
    for (lines, (cb, cr)) in y.chunks_mut(width * down).zip(chroma) {
        for line in lines.chunks_exact_mut(width) {
            for ((pair, &u), &v) in line.chunks_mut(across).zip(cb.iter()).zip(cr.iter()) {
                let (u, v) = (i32::from(u) - 128, i32::from(v) - 128);
                let add = u * m[0] + v * m[1] + t.add;
                for s in pair {
                    *s = round16(i32::from(*s) * t.y + add).clamp(16, 235) as u8;
                }
            }
        }
        for (b, r) in cb.iter_mut().zip(cr.iter_mut()) {
            let (u, v) = (i32::from(*b) - 128, i32::from(*r) - 128);
            *b = (round16(u * m[2] + v * m[3]) + 128).clamp(16, 240) as u8;
            *r = (round16(u * m[4] + v * m[5]) + 128).clamp(16, 240) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{AlphaMode, ColorConfig, planes_to_rgba, rgba_to_planes, to_bt709};
    use crate::shq::{Fourcc, Plane};

    /// Full range's ends become limited range's, in every matrix; grey stays grey.
    #[test]
    fn full_range_greys_land_on_the_limited_levels() {
        for matrix in [Matrix::Bt601, Matrix::Bt709, Matrix::Bt2020] {
            let (mut y, mut cb, mut cr) = (vec![0, 255, 128, 64], vec![128; 2], vec![128; 2]);
            planes(&mut y, &mut cb, &mut cr, 4, 2, &terms(matrix, false));
            assert_eq!(y, [16, 235, 126, 71], "{matrix:?}");
            assert_eq!((cb, cr), (vec![128; 2], vec![128; 2]));
        }
    }

    /// BT.709 limited to itself changes nothing inside the range.
    #[test]
    fn the_same_colours_are_left_as_they_are() {
        let t = terms(Matrix::Bt709, true);
        assert_eq!((t.y, t.add, t.m), (65536, 0, [0, 0, 65536, 0, 0, 65536]));
    }

    /// Each layout, full range BT.601, against the trip through R'G'B' (flat colours, so
    /// the chroma's filters agree).
    #[test]
    fn a_full_range_picture_matches_the_trip_through_rgb() {
        let (w, h) = (8, 4);
        let from = ColorConfig {
            matrix: Matrix::Bt601,
            limited: false,
            ..ColorConfig::default()
        };
        for (layout, cw, ch) in [
            (Fourcc::Shq2, 4, 4),
            (Fourcc::Shq0, 4, 2),
            (Fourcc::Shq4, 8, 4),
        ] {
            for (y, cb, cr) in [(120, 110, 140), (60, 128, 128), (200, 140, 120)] {
                let plane = |width: usize, height: usize, v: u8| Plane {
                    width,
                    height,
                    data: vec![v; width * height],
                };
                let src = [plane(w, h, y), plane(cw, ch, cb), plane(cw, ch, cr)];
                let rgba = planes_to_rgba(&src, w, h, AlphaMode::Opaque, &from);
                let want = rgba_to_planes(
                    &rgba,
                    w,
                    h,
                    w * 4,
                    layout,
                    AlphaMode::Opaque,
                    &ColorConfig::default(),
                );
                let got = to_bt709(&src, w, h, layout, &from);
                for k in 0..3 {
                    assert_eq!(got[k].data.len(), want[k].data.len());
                    let near = got[k].data.iter().zip(&want[k].data);
                    assert!(
                        near.clone().all(|(a, b)| a.abs_diff(*b) <= 2),
                        "{layout:?} plane {k}: {} against {}",
                        got[k].data[0],
                        want[k].data[0]
                    );
                }
            }
        }
    }

    /// An odd size in 4:2:0: every luma sample is converted, the last row and column too.
    #[test]
    fn an_odd_picture_is_converted_to_its_edges() {
        let (mut y, mut cb, mut cr) = (vec![255; 5 * 3], vec![128; 3 * 2], vec![128; 3 * 2]);
        planes(&mut y, &mut cb, &mut cr, 5, 3, &terms(Matrix::Bt709, false));
        assert!(y.iter().all(|&v| v == 235));
    }
}
