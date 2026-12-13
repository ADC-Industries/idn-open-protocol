//! The compositor on the CPU (spec/extensions/idn-switcher.md §S.4, §S.5, §S.9): the
//! program bus with its transition, then each overlay on air, then fade to black. Every
//! operation works plane by plane in bands of rows on scoped threads.
//!
//! The picture composed into (the program bus's) may be 4:2:0 (§S.2a), and so may the
//! pictures taken from: each operation is written for one 4:2:2 row at a time (picture
//! row `k`, each source's chroma row for it), and a 4:2:0 chroma row, which serves two
//! picture rows, is made from both and averaged, rounded up, as `Frame::into_420` and the
//! GPU's 4:2:0 compositor do; once when both come out the same (a mix of 4:2:0 pictures,
//! a fade, a wipe across).

use crate::frame::{Frame, Sampling, Ycc, mean_up};

/// A transition's kind (§S.4).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Cut,
    /// A dissolve.
    Mix,
    /// The new picture comes in from one side (or grows from the centre), with a soft
    /// edge of `soft` (0–0.2 of the frame).
    Wipe(Direction, f32),
    /// Dip through black: the program fades out, then the preview in.
    Fade,
    /// A luma wipe (§S.14): the preview shows where input `pattern`'s picture (greyscale)
    /// is darker than the position (lighter, `invert`ed), with a soft edge of `soft`.
    Luma {
        pattern: u32,
        soft: f32,
        invert: bool,
    },
    /// A stinger (§S.14): stinger slot 1–8's clip over the bus; program and preview swap
    /// at its cut point.
    Stinger(u8),
    /// The preview grows from the centre over the program, eased in and out, until it
    /// fills the frame ([`zoom_rect`]).
    Zoom,
}

/// Where a zoom's preview is at `t` in a `w` × `h` frame: x (even), y, width, height,
/// centred, its size eased in and out (smoothstep) from nothing to the whole frame.
pub fn zoom_rect(w: usize, h: usize, t: f32) -> (usize, usize, usize, usize) {
    let t = t.clamp(0.0, 1.0);
    let s = t * t * (3.0 - 2.0 * t);
    let zw = (((w as f32 * s).round() as usize) & !1).min(w);
    let zh = ((h as f32 * s).round() as usize).min(h);
    (((w - zw) / 2) & !1, (h - zh) / 2, zw, zh)
}

/// Where a wipe's new picture comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// From the left edge.
    Left,
    Right,
    /// From the top.
    Down,
    /// From the bottom.
    Up,
    /// A circle growing from the centre.
    Circle,
}

impl Kind {
    /// `cut`, `mix`, `wipe-left`…, `fade`.
    pub fn name(self) -> String {
        match self {
            Kind::Cut => "cut".into(),
            Kind::Mix => "mix".into(),
            Kind::Fade => "fade".into(),
            Kind::Luma { .. } => "luma".into(),
            Kind::Stinger(n) => format!("stinger-{n}"),
            Kind::Zoom => "zoom".into(),
            Kind::Wipe(d, _) => format!(
                "wipe-{}",
                match d {
                    Direction::Left => "left",
                    Direction::Right => "right",
                    Direction::Down => "down",
                    Direction::Up => "up",
                    Direction::Circle => "circle",
                }
            ),
        }
    }

    /// From [`name`](Self::name), with the wipe's soft edge.
    pub fn parse(s: &str, soft: f32) -> Option<Kind> {
        let soft = soft.clamp(0.0, 0.2);
        Some(match s {
            "cut" => Kind::Cut,
            "mix" => Kind::Mix,
            "fade" => Kind::Fade,
            "wipe-left" | "wipe" => Kind::Wipe(Direction::Left, soft),
            "wipe-right" => Kind::Wipe(Direction::Right, soft),
            "wipe-down" => Kind::Wipe(Direction::Down, soft),
            "wipe-up" => Kind::Wipe(Direction::Up, soft),
            "wipe-circle" => Kind::Wipe(Direction::Circle, soft),
            "zoom" => Kind::Zoom,
            s if s.starts_with("stinger-") => {
                let n: u8 = s["stinger-".len()..].parse().ok()?;
                if !(1..=8).contains(&n) {
                    return None;
                }
                Kind::Stinger(n)
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum P {
    Y,
    Cb,
    Cr,
}

fn plane(f: &Frame, p: P) -> &[u8] {
    match p {
        P::Y => f.y(),
        P::Cb => f.cb(),
        P::Cr => f.cr(),
    }
}

/// The level black has in a plane.
fn black(p: P) -> u8 {
    if p == P::Y { Ycc::BLACK.0 } else { 128 }
}

/// Bands to split a plane of `samples` into: enough to finish a 2160p layer in a few ms,
/// few enough that a busy machine (decoders, a browser) doesn't hold the frame up waiting
/// for the slowest of many short threads.
fn threads(samples: usize) -> usize {
    let cores = crate::par::threads();
    if samples > 1920 * 1080 {
        cores.min(8)
    } else {
        (cores / 2).clamp(1, 4)
    }
}

/// An operation on one row: `(plane, picture row k, the row)`. For chroma, the row as it
/// would be at 4:2:2 for picture row `k`.
type RowOp<'a> = dyn Fn(P, usize, &mut [u8]) + Sync + 'a;

/// Whether an operation makes the same chroma for picture rows `k0` and `k1`, given the
/// same row to start from (then a 4:2:0 row is made once, not twice and averaged).
type SameRows<'a> = dyn Fn(usize, usize) -> bool + Sync + 'a;

/// Runs `op` over every row of `out`'s planes, in bands of rows in parallel. A 4:2:2
/// chroma row is picture row `k`'s; a 4:2:0 one serves two ([`pair`]).
fn each_row(out: &mut Frame, op: &RowOp<'_>, same: &SameRows<'_>) {
    let (w, h, s) = (out.width, out.height, out.sampling);
    let (cw, ch) = (Frame::chroma_width(w), out.chroma_height());
    let bands = if w * h >= 320 * 180 {
        threads(w * h)
    } else {
        1
    };
    // (Its own planes: copied first if it shares them, as a copy of a picture does.)
    let [y, cb, cr] = out.planes_mut();
    crate::par::scope(|sc| {
        for (p, data, pw, rows) in [(P::Y, y, w, h), (P::Cb, cb, cw, ch), (P::Cr, cr, cw, ch)] {
            if pw == 0 || rows == 0 {
                continue;
            }
            let per = rows.div_ceil(bands).max(1);
            for (i, band) in data.chunks_mut(per * pw).enumerate() {
                sc.spawn(move || {
                    // `pair`'s second row, made once a band (a row each before).
                    let mut second = Vec::new();
                    for (r, line) in band.chunks_mut(pw).enumerate() {
                        let j = i * per + r;
                        if p == P::Y {
                            op(p, j, line);
                        } else {
                            let (k0, k1) = s.rows_of(j, h);
                            let run = |k: usize, l: &mut [u8]| op(p, k, l);
                            pair(line, &mut second, (k0, k1), same, &run);
                        }
                    }
                });
            }
        }
    });
}

/// One chroma row made by `run` for picture rows `k0` and `k1` (the same row for 4:2:2),
/// each from the row as it was, the two averaged rounded up; once when they are one row or
/// `same` says they come out alike. `second`: room for the second row.
fn pair(
    line: &mut [u8],
    second: &mut Vec<u8>,
    (k0, k1): (usize, usize),
    same: &SameRows<'_>,
    run: &dyn Fn(usize, &mut [u8]),
) {
    if k0 == k1 || same(k0, k1) {
        return run(k0, line);
    }
    second.clear();
    second.extend_from_slice(line);
    run(k0, line);
    run(k1, second.as_mut_slice());
    for (a, &b) in line.iter_mut().zip(second.iter()) {
        *a = mean_up(*a, b);
    }
}

/// `f`'s row of plane `p` serving picture row `k` (its own chroma row for it).
fn row_of(f: &Frame, p: P, k: usize) -> &[u8] {
    let width = pw(f.width, p);
    let r = if p == P::Y {
        k
    } else {
        f.sampling.chroma_row(k)
    };
    &plane(f, p)[r * width..(r + 1) * width]
}

/// Whether `f`'s chroma is the same for picture rows `k0` and `k1`: one 4:2:0 row, or two
/// equal 4:2:2 rows (a 4:2:0 source's, written twice).
fn chroma_same(f: &Frame, k0: usize, k1: usize) -> bool {
    let (a, b) = (f.sampling.chroma_row(k0), f.sampling.chroma_row(k1));
    a == b
        || (row_of(f, P::Cb, k0) == row_of(f, P::Cb, k1)
            && row_of(f, P::Cr, k0) == row_of(f, P::Cr, k1))
}

/// Any picture row's operation the same (no position in it, nothing read per row).
fn always(_: usize, _: usize) -> bool {
    true
}

/// `f` (a copy) with its chroma as `s`.
fn copy_as(f: &Frame, s: Sampling) -> Frame {
    f.clone().into_sampling(s)
}

/// `a` + (`b` − `a`) × `w` / 256.
#[inline]
fn lerp(a: u8, b: u8, w: u32) -> u8 {
    ((a as u32 * (256 - w) + b as u32 * w + 128) >> 8) as u8
}

/// A luma wipe (§S.14) from `a` to `b` at `t`: `pattern` (the same size) decides where `b`
/// shows — where its luma, as 0–1 from limited range (1 − that when `invert`), is below the
/// position, with a soft edge of `soft` — by the wipes' weight. A chroma sample takes the
/// mean of its two pixels' pattern.
pub fn luma(a: &Frame, b: &Frame, pattern: &Frame, soft: f32, invert: bool, t: f32) -> Frame {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return a.clone();
    }
    if t >= 1.0 {
        return copy_as(b, a.sampling);
    }
    let soft = soft.clamp(0.0, 1.0);
    // The pattern's level (0..=255 of 16..235) to the new picture's weight, once.
    let table: [u32; 256] = std::array::from_fn(|v| {
        let mut s = ((v as f32 - 16.0) / 219.0).clamp(0.0, 1.0);
        if invert {
            s = 1.0 - s;
        }
        wipe_weight(s, t, soft)
    });
    let mut out = a.clone();
    out.a = None;
    each_row(
        &mut out,
        &|p, k, line| {
            let pat = row_of(pattern, P::Y, k);
            for (i, (v, &n)) in line.iter_mut().zip(row_of(b, p, k)).enumerate() {
                let level = if p == P::Y {
                    pat[i] as u32
                } else {
                    let l = pat[2 * i] as u32;
                    (l + *pat.get(2 * i + 1).unwrap_or(&pat[2 * i]) as u32).div_ceil(2)
                };
                let wt = table[level as usize];
                if wt != 0 {
                    *v = lerp(*v, n, wt);
                }
            }
        },
        &|k0, k1| chroma_same(b, k0, k1) && row_of(pattern, P::Y, k0) == row_of(pattern, P::Y, k1),
    );
    out
}

/// A wipe's new-picture weight (0..=256) at position `s` (0..1) at `t`, edge `soft`.
fn wipe_weight(s: f32, t: f32, soft: f32) -> u32 {
    let m = if soft > 0.0 {
        ((t * (1.0 + soft) - s) / soft).clamp(0.0, 1.0)
    } else if s < t {
        1.0
    } else {
        0.0
    };
    (m * 256.0).round() as u32
}

/// The program bus during a transition from `a` (program) to `b` (preview) at `t`
/// (0.0–1.0); both at the same size, either 4:2:2 or 4:2:0. The result's chroma is laid
/// out as `a`'s (§S.2a).
pub fn transition(a: &Frame, b: &Frame, kind: Kind, t: f32) -> Frame {
    let t = t.clamp(0.0, 1.0);
    match kind {
        Kind::Cut => {
            if t < 1.0 {
                a.clone()
            } else {
                copy_as(b, a.sampling)
            }
        }
        // A stinger's bus is the program; the swap and its clip are the caller's.
        Kind::Stinger(_) => a.clone(),
        _ if t <= 0.0 => a.clone(),
        _ if t >= 1.0 => copy_as(b, a.sampling),
        // Without its pattern (see `luma`): a mix.
        Kind::Mix | Kind::Luma { .. } => {
            let w = (t * 256.0).round() as u32;
            let mut out = a.clone();
            out.a = None;
            each_row(
                &mut out,
                &|p, k, line| {
                    for (v, &n) in line.iter_mut().zip(row_of(b, p, k)) {
                        *v = lerp(*v, n, w);
                    }
                },
                &|k0, k1| chroma_same(b, k0, k1),
            );
            out
        }
        Kind::Zoom => {
            let (x, y, zw, zh) = zoom_rect(a.width, a.height, t);
            let mut out = a.clone();
            out.a = None;
            if zw >= 2 && zh >= 1 {
                // (Scaled at 4:2:2, as the GPU samples a layer for each picture row.)
                let small = b.scaled((0.0, 0.0, 1.0, 1.0), zw, zh);
                key_at(&mut out, &small, x, y, 1.0);
            }
            out
        }
        Kind::Fade => {
            // First half: the program to black; second: black to the preview.
            let (mut out, w) = if t < 0.5 {
                (a.clone(), (t * 512.0).round() as u32)
            } else {
                (copy_as(b, a.sampling), ((1.0 - t) * 512.0).round() as u32)
            };
            out.a = None;
            towards_black(&mut out, w.min(256));
            out
        }
        Kind::Wipe(dir, soft) => wipe(a, b, dir, soft, t),
    }
}

/// Every sample of `f` `w` (0..=256) of the way to black.
fn towards_black(f: &mut Frame, w: u32) {
    each_row(
        f,
        &|p, _, line| {
            let k = black(p);
            for v in line.iter_mut() {
                *v = lerp(*v, k, w);
            }
        },
        &always,
    );
}

/// A wipe (§S.4) from `a` to `b` at `t`, from `dir`, its edge `soft`.
fn wipe(a: &Frame, b: &Frame, dir: Direction, soft: f32, t: f32) -> Frame {
    let (fw, fh) = (a.width as f32, a.height as f32);
    let mut out = a.clone();
    out.a = None;
    // The new picture's weight (0..=256) at a position s (0..1 along the wipe).
    let weight = move |s: f32| wipe_weight(s, t, soft);
    // Chroma samples sit between two luma columns.
    let x_of = |p: P, i: usize| {
        let xscale = if p == P::Y { 1.0 } else { 2.0 };
        i as f32 * xscale + xscale / 2.0
    };
    // `b`'s row `s` keyed over `line` by `k(i)`, sample by sample.
    let blend = |line: &mut [u8], s: &[u8], k: &dyn Fn(usize) -> u32| {
        for (i, (v, &n)) in line.iter_mut().zip(s).enumerate() {
            let k = k(i);
            if k != 0 {
                *v = lerp(*v, n, k);
            }
        }
    };
    match dir {
        // A straight wipe: the weight depends on the column only, so it is worked out once
        // per plane, not per sample (a wipe held near its start took up to 43 ms a frame).
        Direction::Left | Direction::Right => {
            let across = |p: P| -> Vec<u32> {
                (0..pw(a.width, p))
                    .map(|i| {
                        let s = x_of(p, i) / fw;
                        weight(if dir == Direction::Left { s } else { 1.0 - s })
                    })
                    .collect()
            };
            let (wy, wc) = (across(P::Y), across(P::Cb));
            each_row(
                &mut out,
                &|p, k, line| {
                    let w = if p == P::Y { &wy } else { &wc };
                    blend(line, row_of(b, p, k), &|i| w[i]);
                },
                &|k0, k1| chroma_same(b, k0, k1),
            );
        }
        // The weight depends on the row only.
        Direction::Down | Direction::Up => {
            let down = |k: usize| {
                let y = k as f32 + 0.5;
                weight(if dir == Direction::Down {
                    y / fh
                } else {
                    1.0 - y / fh
                })
            };
            each_row(
                &mut out,
                &|p, k, line| {
                    let w = down(k);
                    if w != 0 {
                        blend(line, row_of(b, p, k), &|_| w);
                    }
                },
                &|k0, k1| down(k0) == down(k1) && chroma_same(b, k0, k1),
            );
        }
        // A circle: squared distances against the edge's two radii; a square root only
        // within the soft edge.
        Direction::Circle => {
            let half_diag = (fw * fw + fh * fh).sqrt() / 2.0;
            let edge = t * (1.0 + soft);
            let (r_in, r_out) = ((edge - soft).max(0.0) * half_diag, edge * half_diag);
            let (in2, out2) = (r_in * r_in, r_out * r_out);
            let dy_of = |k: usize| k as f32 + 0.5 - fh / 2.0;
            let outside = |k: usize| dy_of(k) * dy_of(k) >= out2;
            each_row(
                &mut out,
                &|p, k, line| {
                    let dy = dy_of(k);
                    if dy * dy >= out2 {
                        return; // the whole row is outside
                    }
                    for (i, (v, &n)) in line.iter_mut().zip(row_of(b, p, k)).enumerate() {
                        let dx = x_of(p, i) - fw / 2.0;
                        let d2 = dx * dx + dy * dy;
                        if d2 <= in2 {
                            *v = n;
                        } else if d2 < out2 {
                            *v = lerp(*v, n, weight(d2.sqrt() / half_diag));
                        }
                    }
                },
                &|k0, k1| outside(k0) && outside(k1),
            );
        }
    }
    out
}

fn pw(width: usize, p: P) -> usize {
    if p == P::Y {
        width
    } else {
        Frame::chroma_width(width)
    }
}

/// Keys `src` (same size as `dst`) over `dst` by its alpha (opaque without one) times
/// `opacity` (0.0–1.0): a full-frame overlay (§S.5).
pub fn key(dst: &mut Frame, src: &Frame, opacity: f32) {
    key_at(dst, src, 0, 0, opacity);
}

/// Keys `src` over the part of `dst` with its top left at (`x`, `y`) (`x` even), clipped.
/// Either may be 4:2:0 (§S.2a).
pub fn key_at(dst: &mut Frame, src: &Frame, x: usize, y: usize, opacity: f32) {
    let o = (opacity.clamp(0.0, 1.0) * 256.0).round() as u32;
    key_at_by(dst, src, (x, y), o, &|_, v| v);
}

/// As [`key_at`], at opacity `o` (0–256), each luma sample `luma(under, over)` before the
/// mix by coverage (a scene item's blend, `scene.rs`); chroma mixes as it is.
pub(crate) fn key_at_by(
    dst: &mut Frame,
    src: &Frame,
    (x, y): (usize, usize),
    o: u32,
    luma: &(dyn Fn(u8, u8) -> u8 + Sync),
) {
    if o == 0 || x >= dst.width || y >= dst.height {
        return;
    }
    if src.deferred() {
        return key_at_by(dst, &src.pixels(), (x, y), o, luma);
    }
    let (dw, sw) = (dst.width, src.width);
    let (dcw, scw) = (Frame::chroma_width(dw), Frame::chroma_width(sw));
    let n = sw.min(dw - x); // pixels per row
    let cn = scw.min(dcw - x / 2);
    let rows = src.height.min(dst.height - y);
    let alpha = src.a.as_deref();
    // The weight 0..=256 of each coverage, worked out once rather than per sample.
    let table: [u32; 256] = std::array::from_fn(|a| (a as u32 * o + 127) / 255);
    let weight = |a: u8| table[a as usize];
    let inside = |k: usize| k >= y && k < y + rows;
    let alpha_row = |sr: usize| alpha.map(|a| &a[sr * sw..sr * sw + sw]);
    each_row(
        dst,
        &|p, k, line| {
            if !inside(k) {
                return;
            }
            let sr = k - y;
            match p {
                P::Y => {
                    let d = &mut line[x..x + n];
                    let sv = &row_of(src, p, sr)[..n];
                    match alpha_row(sr) {
                        None => d
                            .iter_mut()
                            .zip(sv)
                            .for_each(|(d, &v)| *d = lerp(*d, luma(*d, v), o.min(256))),
                        Some(av) => {
                            for ((d, &v), &a) in d.iter_mut().zip(sv).zip(&av[..n]) {
                                *d = lerp(*d, luma(*d, v), weight(a));
                            }
                        }
                    }
                }
                _ => {
                    let d = &mut line[x / 2..x / 2 + cn];
                    let sv = &row_of(src, p, sr)[..cn];
                    match alpha_row(sr) {
                        None => d
                            .iter_mut()
                            .zip(sv)
                            .for_each(|(d, &v)| *d = lerp(*d, v, o.min(256))),
                        Some(ar) => {
                            // A chroma sample covers two pixels: their mean coverage.
                            for (i, (d, &v)) in d.iter_mut().zip(sv).enumerate() {
                                let l = ar[2 * i] as u32;
                                let r = *ar.get(2 * i + 1).unwrap_or(&ar[2 * i]) as u32;
                                *d = lerp(*d, v, weight((l + r).div_ceil(2) as u8));
                            }
                        }
                    }
                }
            }
        },
        // Both rows alike: both outside, or both inside with the same chroma and
        // coverage.
        &|k0, k1| match (inside(k0), inside(k1)) {
            (false, false) => true,
            (true, true) => {
                chroma_same(src, k0 - y, k1 - y) && alpha_row(k0 - y) == alpha_row(k1 - y)
            }
            _ => false,
        },
    );
}

/// A picture-in-picture (§S.5): `src` (already scaled to the rectangle's size) at
/// (`x`, `y`) of `dst` (x even), with a border `border` px wide in `colour` around it,
/// keyed by `opacity`. Only the rectangle is touched.
pub fn pip(
    dst: &mut Frame,
    src: &Frame,
    x: usize,
    y: usize,
    border: usize,
    colour: Ycc,
    opacity: f32,
) {
    let b = border.min(dst.width / 4);
    if b > 0 {
        let (bx0, by0) = (x.saturating_sub(b) & !1, y.saturating_sub(b));
        let (bx1, by1) = (
            (x + src.width + b).min(dst.width),
            (y + src.height + b).min(dst.height),
        );
        if bx1 > bx0 && by1 > by0 {
            key_at(
                dst,
                &Frame::solid(bx1 - bx0, by1 - by0, colour),
                bx0,
                by0,
                opacity,
            );
        }
    }
    key_at(dst, src, x, y, opacity);
}

/// Fade to black (§S.4): the whole picture towards black by `t` (1.0: black).
pub fn to_black(f: &mut Frame, t: f32) {
    let w = (t.clamp(0.0, 1.0) * 256.0).round() as u32;
    if w == 0 {
        return;
    }
    towards_black(f, w);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The zoom: nothing of the preview at the start, all of it at the end; halfway, the
    /// preview in a centred rectangle (eased: half the frame each way), the program around.
    #[test]
    fn a_zoom_grows_the_preview_from_the_centre() {
        let (w, h) = (64, 36);
        let a = Frame::solid(w, h, Ycc(40, 128, 128));
        let b = Frame::solid(w, h, Ycc(200, 128, 128));
        assert_eq!(zoom_rect(w, h, 0.0), (32, 18, 0, 0));
        assert_eq!(zoom_rect(w, h, 1.0), (0, 0, w, h));
        let (x, y, zw, zh) = zoom_rect(w, h, 0.5);
        assert_eq!((x, y, zw, zh), (16, 9, 32, 18));
        let at = |f: &Frame, px: usize, py: usize| f.y()[py * w + px];
        let mid = transition(&a, &b, Kind::Zoom, 0.5);
        assert_eq!(at(&mid, w / 2, h / 2), 200, "the preview in the middle");
        assert_eq!(at(&mid, 2, 2), 40, "the program at the edge");
        assert_eq!(at(&transition(&a, &b, Kind::Zoom, 0.05), 2, 2), 40);
        assert_eq!(transition(&a, &b, Kind::Zoom, 1.0).y(), b.y());
        assert_eq!(Kind::parse("zoom", 0.0), Some(Kind::Zoom));
        assert_eq!(Kind::Zoom.name(), "zoom");
    }

    fn pair() -> (Frame, Frame) {
        (
            Frame::solid(1280, 720, Ycc(60, 100, 200)),
            Frame::solid(1280, 720, Ycc(200, 160, 40)),
        )
    }

    #[test]
    fn a_cut_is_exact_and_a_mix_is_the_mean() {
        let (a, b) = pair();
        assert_eq!(transition(&a, &b, Kind::Cut, 0.5), a);
        assert_eq!(transition(&a, &b, Kind::Cut, 1.0), b);
        let m = transition(&a, &b, Kind::Mix, 0.5);
        assert!(m.y().iter().all(|&v| v == 130));
        assert!(m.cb().iter().all(|&v| v == 130) && m.cr().iter().all(|&v| v == 120));
    }

    #[test]
    fn a_wipe_from_the_left_covers_its_share() {
        let (a, b) = pair();
        let w = transition(&a, &b, Kind::Wipe(Direction::Left, 0.0), 0.25);
        let row = &w.y()[360 * 1280..361 * 1280];
        assert!(row[..318].iter().all(|&v| v == 200), "left quarter new");
        assert!(row[322..].iter().all(|&v| v == 60), "the rest old");
        // A soft edge ramps instead.
        let s = transition(&a, &b, Kind::Wipe(Direction::Left, 0.1), 0.5);
        let r = &s.y()[360 * 1280..361 * 1280];
        assert!(r[..400].iter().all(|&v| v == 200) && r[900..].iter().all(|&v| v == 60));
        assert!(r[600] > 60 && r[600] < 200, "{}", r[600]);
        // Circle: the centre first.
        let c = transition(&a, &b, Kind::Wipe(Direction::Circle, 0.0), 0.3);
        assert_eq!(c.y()[360 * 1280 + 640], 200);
        assert_eq!(c.y()[5 * 1280 + 5], 60);
    }

    #[test]
    fn a_fade_dips_through_black() {
        let (a, b) = pair();
        let q = transition(&a, &b, Kind::Fade, 0.25);
        assert_eq!(q.y()[0], 38); // half way from 60 to 16
        assert_eq!(transition(&a, &b, Kind::Fade, 0.5).y()[0], 16);
        assert_eq!(transition(&a, &b, Kind::Fade, 0.75).y()[0], 108); // half way 16 → 200
        assert_eq!(transition(&a, &b, Kind::Fade, 1.0), b);
    }

    #[test]
    fn keys_follow_alpha() {
        let (mut dst, _) = pair();
        let mut lower = Frame::solid(1280, 720, Ycc::WHITE);
        let mut a = vec![0u8; 1280 * 720];
        a[600 * 1280..].fill(255); // the bottom: opaque
        a[300 * 1280..301 * 1280].fill(128); // a line half covered
        lower.a = Some(a);
        key(&mut dst, &lower, 1.0);
        assert_eq!(dst.y()[100 * 1280 + 10], 60, "transparent leaves");
        assert_eq!(dst.y()[650 * 1280 + 10], 235, "opaque replaces");
        assert_eq!(dst.y()[300 * 1280 + 10], 148, "half blends");
        assert_eq!(dst.cb()[650 * 640 + 10], 128);
        // An overlay half faded in.
        let (mut d2, _) = pair();
        key(&mut d2, &lower, 0.5);
        assert_eq!(d2.y()[650 * 1280 + 10], 148);
    }

    #[test]
    fn a_pip_lands_in_its_rectangle_with_its_border() {
        let (mut dst, b) = pair();
        let small = b.scaled((0.0, 0.0, 1.0, 1.0), 320, 180);
        pip(&mut dst, &small, 900, 40, 4, Ycc::WHITE, 1.0);
        assert_eq!(dst.y()[100 * 1280 + 1000], 200, "inside: the picture");
        assert_eq!(dst.y()[38 * 1280 + 1000], 235, "the border above it");
        assert_eq!(dst.y()[100 * 1280 + 898], 235, "and left of it");
        assert_eq!(dst.y()[400 * 1280 + 1000], 60, "below: the program");
        assert_eq!(dst.y()[100 * 1280 + 800], 60);
    }

    #[test]
    fn fade_to_black_reaches_black() {
        let (mut a, _) = pair();
        to_black(&mut a, 1.0);
        assert_eq!(a, Frame::black(1280, 720));
    }
}

#[cfg(test)]
mod luma_tests {
    use super::*;

    /// A left-to-right ramp as the pattern: at the half, the left half is the new picture.
    #[test]
    fn a_ramp_pattern_wipes_like_a_wipe() {
        let (w, h) = (64, 8);
        let a = Frame::solid(w, h, Ycc::BLACK);
        let b = Frame::solid(w, h, Ycc::WHITE);
        let mut ramp = Frame::solid(w, h, Ycc::BLACK);
        let ry = ramp.y_mut();
        for r in 0..h {
            for x in 0..w {
                ry[r * w + x] = (16 + x * 219 / (w - 1)) as u8;
            }
        }
        let out = luma(&a, &b, &ramp, 0.0, false, 0.5);
        assert_eq!(out.y()[3 * w + 5], 235, "left: the new picture");
        assert_eq!(out.y()[3 * w + 60], 16, "right: still the old");
        let inv = luma(&a, &b, &ramp, 0.0, true, 0.5);
        assert_eq!(inv.y()[3 * w + 5], 16, "inverted: the other way");
        assert_eq!(inv.y()[3 * w + 60], 235);
        assert_eq!(
            luma(&a, &b, &ramp, 0.1, false, 1.0).y()[0],
            235,
            "done: the new picture"
        );
        assert_eq!(Kind::parse("stinger-3", 0.0), Some(Kind::Stinger(3)));
        assert_eq!(Kind::parse("stinger-9", 0.0), None);
        assert_eq!(Kind::Stinger(3).name(), "stinger-3");
    }

    /// §S.2a: composed in 4:2:0, each transition (and a luma wipe by its pattern) is the
    /// 4:2:2 one averaged down by `into_420`, to the bit, at an even and an odd height.
    /// (The zoom's preview is scaled from its own chroma rows: pictures alike all the way
    /// down there, so its 4:2:0 half scales the same.)
    #[test]
    fn transitions_in_420_are_the_422_ones_averaged_down() {
        use crate::frame::varied;
        let kinds = [
            Kind::Cut,
            Kind::Mix,
            Kind::Fade,
            Kind::Zoom,
            Kind::Stinger(1),
            Kind::Wipe(Direction::Left, 0.0),
            Kind::Wipe(Direction::Right, 0.2),
            Kind::Wipe(Direction::Down, 0.1),
            Kind::Wipe(Direction::Up, 0.0),
            Kind::Wipe(Direction::Circle, 0.15),
        ];
        for (w, h) in [(64, 36), (66, 35)] {
            for kind in kinds {
                let flat = kind == Kind::Zoom;
                let (a, b) = (varied(w, h, 1, flat), varied(w, h, 2, flat));
                let (a4, b4) = (a.clone().into_420(), b.clone().into_420());
                for t in [0.0, 0.3, 0.5, 0.77, 1.0] {
                    let got = transition(&a4, &b4, kind, t);
                    assert_eq!(got.sampling, Sampling::S420, "{kind:?}");
                    let want = transition(&a, &b, kind, t).into_420();
                    assert_eq!(got, want, "{kind:?} at {t}, {w}x{h}");
                }
            }
            // A luma wipe: the pattern's own rows (4:2:2, every row different).
            let (a, b) = (varied(w, h, 3, false), varied(w, h, 4, false));
            let pattern = varied(w, h, 5, false);
            for (soft, invert, t) in [(0.0, false, 0.4), (0.2, true, 0.6)] {
                let got = luma(
                    &a.clone().into_420(),
                    &b.clone().into_420(),
                    &pattern,
                    soft,
                    invert,
                    t,
                );
                let want = luma(&a, &b, &pattern, soft, invert, t).into_420();
                assert_eq!(got, want, "luma wipe {soft} {invert} {t}, {w}x{h}");
            }
            // Fade to black on a 4:2:0 program.
            let mut got = a.clone().into_420();
            to_black(&mut got, 0.35);
            let mut want = a.clone();
            to_black(&mut want, 0.35);
            assert_eq!(got, want.into_420(), "fade to black, {w}x{h}");
        }
    }

    /// §S.2a: keyed onto a 4:2:0 picture (a 4:2:2 overlay with alpha and chroma differing
    /// row by row, at odd rows and clipped, faded too), the 4:2:2 key averaged down, to the
    /// bit; a 4:2:0 overlay keyed onto a 4:2:2 picture as its 4:2:2 form is.
    #[test]
    fn keys_in_420_are_the_422_ones_averaged_down() {
        use crate::frame::varied;
        let (w, h) = (64, 35);
        let dst = varied(w, h, 1, false);
        let mut src = varied(30, 15, 2, false);
        let scw = Frame::chroma_width(30);
        for r in (1..15).step_by(2) {
            src.cr_mut()[r * scw..(r + 1) * scw]
                .iter_mut()
                .for_each(|v| *v = v.wrapping_add(7));
        }
        src.a = Some((0..30 * 15).map(|i| ((i * 37) % 256) as u8).collect());
        for (x, y) in [(0, 0), (10, 7), (40, 30), (2, 1)] {
            for o in [1.0, 0.6] {
                let mut want = dst.clone();
                key_at(&mut want, &src, x, y, o);
                let mut got = dst.clone().into_420();
                key_at(&mut got, &src, x, y, o);
                assert_eq!(got, want.into_420(), "at ({x}, {y}), {o}");
            }
        }
        let mut small = varied(30, 15, 3, false).into_420();
        small.a = src.a.clone();
        let mut want = dst.clone();
        key_at(&mut want, &small.clone().into_422(), 10, 7, 0.8);
        let mut got = dst.clone();
        key_at(&mut got, &small, 10, 7, 0.8);
        assert_eq!(got, want, "a 4:2:0 overlay");
    }
}
