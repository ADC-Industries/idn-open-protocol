//! Pictures' geometry and scaling, one copy of each rule: where a picture goes fitted into
//! another size ([`Letterbox`]), a size kept inside a limit ([`fit_within`]), and planes
//! scaled on the library's worker pool: area averaging (a sender scaling a picture down for
//! a receiver that asked for less) and bilinear with a crop, averaged below half size (the
//! switcher's tiles, picture-in-pictures, virtual shots and filters, with its shaders and
//! the encoders' beside them: [`taps_at`], [`TAPS_WGSL`]). The switcher's own started
//! threads for every plane of every picture (up to 24 a picture, 78 ms of CPU for a 1080p
//! to 4K upscale that took 9.5 ms) and ignored the machine's thread setting.

use crate::shq::{Plane, Plane16};

/// Where a picture goes inside another size, fitted with its shape kept and centred, bars
/// around (a letterbox): in the switcher's program and mixes, on both of its compositors,
/// and in a virtual camera's picture. Its column is even, so 4:2:2 chroma lines up, and no
/// side is less than one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Letterbox {
    /// The picture's size inside.
    pub w: usize,
    /// Its height inside.
    pub h: usize,
    /// Its left column.
    pub x: usize,
    /// Its top row.
    pub y: usize,
    src_w: usize,
    src_h: usize,
}

impl Letterbox {
    /// A `src_w` × `src_h` picture fitted inside `w` × `h`, its sides (to the nearest) and
    /// its row in whole steps of `step` pixels: 1, or 2 where the picture is packed with
    /// its chroma halved (a camera's YUYV or NV12).
    pub fn fit(src_w: usize, src_h: usize, w: usize, h: usize, step: usize) -> Letterbox {
        let step = step.max(1);
        let k = (w as f64 / src_w.max(1) as f64).min(h as f64 / src_h.max(1) as f64);
        let side = |v: usize, most: usize| {
            let steps = (v as f64 * k / step as f64).round() as usize;
            (steps.max(1) * step).min(most / step * step)
        };
        let (fw, fh) = (side(src_w, w), side(src_h, h));
        Letterbox {
            w: fw,
            h: fh,
            x: ((w - fw) / 2) & !1,
            y: (h - fh) / 2 / step * step,
            src_w,
            src_h,
        }
    }

    /// Its place: x, y, width, height.
    pub fn rect(&self) -> (usize, usize, usize, usize) {
        (self.x, self.y, self.w, self.h)
    }

    /// The source column for column `col` inside (0 to `w`): the nearest sample, a
    /// camera's picture, not a scaler's.
    pub fn src_x(&self, col: usize) -> usize {
        col * self.src_w / self.w.max(1)
    }

    /// The source row for row `row` inside (0 to `h`).
    pub fn src_y(&self, row: usize) -> usize {
        row * self.src_h / self.h.max(1)
    }
}

/// `w` × `h` fitted inside `max` (its shape kept, never larger; no limit, or one of
/// nothing: as it is), with even sides, each at least `least` (what an encoder takes).
pub fn fit_within(
    (w, h): (usize, usize),
    max: Option<(usize, usize)>,
    least: usize,
) -> (usize, usize) {
    let k = match max {
        Some((mw, mh)) if mw > 0 && mh > 0 => {
            (mw as f64 / w.max(1) as f64).min(mh as f64 / h.max(1) as f64)
        }
        _ => 1.0,
    };
    let side = |v: usize| ((v as f64 * k.min(1.0)).round() as usize).max(least) & !1;
    (side(w), side(h))
}

/// Area-average resampling of one plane to `nw` × `nh`.
pub fn area(p: &Plane, nw: usize, nh: usize) -> Plane {
    // Whole numbers of source samples to each (a 1080p screen to IDN Remote's 320 × 180
    // preview, 2160p to 1080p): the mean of each block, summed straight. The weighted
    // passes below took 17% of a core for one 1080p30 preview.
    if nw > 0
        && nh > 0
        && p.width.is_multiple_of(nw)
        && p.height.is_multiple_of(nh)
        && (p.width / nw) * (p.height / nh) <= 1 << 16
    {
        return area_blocks(p, nw, nh);
    }
    Plane {
        width: nw,
        height: nh,
        data: weighted(&p.data, (p.width, p.height), (nw, nh), |v| v.min(255) as u8),
    }
}

/// [`area`] for a plane of 16-bit samples.
pub(crate) fn area16(p: &Plane16, nw: usize, nh: usize) -> Plane16 {
    Plane16 {
        width: nw,
        height: nh,
        data: weighted(&p.data, (p.width, p.height), (nw, nh), |v| {
            v.min(0xffff) as u16
        }),
    }
}

/// The samples of a `pw` × `ph` plane brought to `nw` × `nh`, each the weighted mean of what
/// it covers; `narrow` makes a sample of the rounded mean.
fn weighted<T>(
    data: &[T],
    (pw, ph): (usize, usize),
    (nw, nh): (usize, usize),
    narrow: impl Fn(u64) -> T + Sync,
) -> Vec<T>
where
    T: Copy + Default + Into<u32> + Send + Sync,
{
    /// Weights are in units of 1/2^16; each output's weights sum to exactly 2^16.
    const ONE: u32 = 1 << 16;
    // Per output column (or row): its first source index and how many it covers, with
    // their weights stored flat in `w`.
    struct Spans {
        first: Vec<usize>,
        start: Vec<usize>,
        w: Vec<u32>,
    }
    fn spans(n: usize, max: usize) -> Spans {
        let s = max as f64 / n as f64;
        let mut sp = Spans {
            first: Vec::with_capacity(n),
            start: Vec::with_capacity(n + 1),
            w: Vec::new(),
        };
        for i in 0..n {
            let (a, b) = (i as f64 * s, (i + 1) as f64 * s);
            let first = (a.floor() as usize).min(max - 1);
            let last = (b.ceil() as usize).min(max).max(first + 1);
            sp.first.push(first);
            sp.start.push(sp.w.len());
            let mut left = ONE;
            for k in first..last {
                let x = (((k + 1) as f64).min(b) - (k as f64).max(a)).max(0.0) / s;
                let wk = if k + 1 == last {
                    left
                } else {
                    ((x * ONE as f64).round() as u32).min(left)
                };
                left -= wk;
                sp.w.push(wk);
            }
        }
        sp.start.push(sp.w.len());
        sp
    }
    let (cols, rows) = (spans(nw, pw), spans(nh, ph));
    // Bands of output rows on the worker pool (a 4K picture scaled for one
    // receiver held the output to 34 fps on one thread). Each band runs the horizontal
    // pass over just the source rows it needs, so the results are those of one pass.
    const BAND: usize = 16;
    let mut d = vec![T::default(); nw * nh];
    crate::pool::for_each(d.chunks_mut(nw * BAND).collect(), |bi, out| {
        let (y0, y1) = (bi * BAND, (bi * BAND + BAND).min(nh));
        let src0 = rows.first[y0];
        let src1 = (y0..y1)
            .map(|y| rows.first[y] + rows.start[y + 1] - rows.start[y])
            .max()
            .unwrap_or(src0)
            .min(ph);
        // Horizontal pass into 16.16 fixed point (at most 65535 · 2^16: it fits).
        let mut tmp = vec![0u32; nw * (src1 - src0)];
        for y in src0..src1 {
            let row = &data[y * pw..(y + 1) * pw];
            let t = &mut tmp[(y - src0) * nw..(y - src0 + 1) * nw];
            for (x, o) in t.iter_mut().enumerate() {
                let (f, ws) = (cols.first[x], &cols.w[cols.start[x]..cols.start[x + 1]]);
                *o = ws
                    .iter()
                    .zip(&row[f..])
                    .map(|(&w, &v)| w * Into::<u32>::into(v))
                    .sum();
            }
        }
        // Vertical pass: 32 fractional bits, rounded.
        let mut acc = vec![0u64; nw];
        for y in y0..y1 {
            let (f, ws) = (rows.first[y], &rows.w[rows.start[y]..rows.start[y + 1]]);
            acc.fill(1 << 31);
            for (k, &w) in ws.iter().enumerate() {
                let r = f + k - src0;
                let (wk, src) = (w as u64, &tmp[r * nw..(r + 1) * nw]);
                for x in 0..nw {
                    acc[x] += wk * src[x] as u64;
                }
            }
            for (o, a) in out[(y - y0) * nw..(y - y0 + 1) * nw].iter_mut().zip(&acc) {
                *o = narrow(a >> 32);
            }
        }
    });
    d
}

/// [`area`] where each output sample is the mean of an `fx` × `fy` block of the source.
fn area_blocks(p: &Plane, nw: usize, nh: usize) -> Plane {
    let (fx, fy) = (p.width / nw, p.height / nh);
    let n = (fx * fy) as u32;
    let mut d = vec![0u8; nw * nh];
    const BAND: usize = 16;
    crate::pool::for_each(d.chunks_mut(nw * BAND).collect(), |bi, out| {
        // The block's rows added down first, whole rows at a time (which vectorises), then
        // each block's columns across once: a few bytes at a time across every row, a
        // 640-wide proxy of a 2160p program cost the switcher more than a core.
        let mut col = vec![0u32; nw * fx];
        for (r, o) in out.chunks_mut(nw).enumerate() {
            let y = bi * BAND + r;
            col.fill(0);
            for sy in y * fy..(y + 1) * fy {
                let row = &p.data[sy * p.width..sy * p.width + nw * fx];
                for (c, &v) in col.iter_mut().zip(row) {
                    *c += v as u32;
                }
            }
            for (o, block) in o.iter_mut().zip(col.chunks_exact(fx)) {
                let s: u32 = block.iter().sum();
                *o = ((s + n / 2) / n) as u8;
            }
        }
    });
    Plane {
        width: nw,
        height: nh,
        data: d,
    }
}

/// Above this many source samples to an output sample along an axis (half size, with room
/// for a shader's rounding) the scaler averages all it covers.
const AVERAGED_ABOVE: f64 = 2.0 + 1.0 / 512.0;

/// The most samples an average takes along an axis: farther apart than this many to an
/// output sample they are taken evenly spread (a zoom's first frames, a few pixels
/// wide, read the whole picture for each).
const TAPS_MOST: usize = 16;

/// The scaler's taps along one axis of `n` samples: `take(sample, weight)` for each source
/// sample an output sample is made of, whose middle is at `f` (in samples, 0 the first
/// one's middle) and which covers `step` of them; the weights in 1/256 of a sample.
///
/// Down to half size, the two samples around it (bilinear). Below, every sample it covers
/// by how much of it is inside: two of them alone skipped the rest, and fine detail and
/// text shimmered. [`TAPS_WGSL`] is the same for the shaders: keep them so.
#[inline]
pub fn taps_at(f: f64, step: f64, n: usize, mut take: impl FnMut(usize, u32)) {
    let last = n.saturating_sub(1);
    if step <= AVERAGED_ABOVE {
        let f = f.clamp(0.0, last as f64);
        let a = f as usize;
        let w = ((f - a as f64) * 256.0).round() as u32;
        take(a, 256 - w);
        take((a + 1).min(last), w);
        return;
    }
    let (from, to) = (
        (f + 0.5 - step / 2.0).clamp(0.0, last as f64),
        (f + 0.5 + step / 2.0).clamp(1.0, n.max(1) as f64),
    );
    if step > TAPS_MOST as f64 {
        let every = (to - from) / TAPS_MOST as f64;
        for k in 0..TAPS_MOST {
            take(((from + (k as f64 + 0.5) * every) as usize).min(last), 256);
        }
        return;
    }
    for i in from as usize..to.ceil() as usize {
        let inside = ((i + 1) as f64).min(to) - (i as f64).max(from);
        take(i, (inside * 256.0).round() as u32);
    }
}

/// [`taps_at`] for a shader that has a plane's samples in a buffer: `taps(f, step, n)` for
/// an axis, then `tap_index(t, k)` and `tap_weight(t, k)` for each `k` below `t.count`;
/// `averaged(step)` says whether an axis takes more than its two samples.
pub const TAPS_WGSL: &str = r#"
struct Taps {
    count: u32,
    first: u32,
    last: u32,
    // How the samples are taken: 0 two of them (`at` the second's weight), 1 all from `at`
    // to `end`, 2 one each `end` from `at`.
    way: u32,
    at: f32,
    end: f32,
};

fn averaged(step: f32) -> bool {
    return step > 2.001953125;
}

fn taps(f: f32, step: f32, n: u32) -> Taps {
    let last = n - 1u;
    if !averaged(step) {
        let c = clamp(f, 0.0, f32(last));
        let a = floor(c);
        return Taps(2u, u32(a), last, 0u, round((c - a) * 256.0), 0.0);
    }
    let start = clamp(f + 0.5 - step / 2.0, 0.0, f32(last));
    let end = clamp(f + 0.5 + step / 2.0, 1.0, f32(n));
    if step > 16.0 {
        let every = (end - start) / 16.0;
        return Taps(16u, 0u, last, 2u, start + 0.5 * every, every);
    }
    let first = u32(floor(start));
    return Taps(u32(ceil(end)) - first, first, last, 1u, start, end);
}

fn tap_index(t: Taps, k: u32) -> u32 {
    if t.way == 2u {
        return min(u32(t.at + f32(k) * t.end), t.last);
    }
    return min(t.first + k, t.last);
}

fn tap_weight(t: Taps, k: u32) -> f32 {
    if t.way == 0u {
        return select(t.at, 256.0 - t.at, k == 0u);
    }
    if t.way == 2u {
        return 256.0;
    }
    let i = f32(t.first + k);
    return round(max(min(i + 1.0, t.end) - max(i, t.at), 0.0) * 256.0);
}
"#;

/// Whether a sample covering `step.0` × `step.1` of the source's is averaged along an axis
/// (below half size), not made of the two around it each way.
#[inline]
pub fn averaged(step: (f64, f64)) -> bool {
    step.0.max(step.1) > AVERAGED_ABOVE
}

/// One sample of a `pw` × `ph` plane scaled: its middle at (`fx`, `fy`) in samples,
/// covering `step.0` × `step.1` of them ([`taps_at`]).
pub fn sample_at(
    plane: &[u8],
    (pw, ph): (usize, usize),
    (fx, fy): (f64, f64),
    step: (f64, f64),
) -> u8 {
    let (mut sum, mut all) = (0u64, 0u64);
    taps_at(fy, step.1, ph, |y, wy| {
        let (mut across, mut weights) = (0u32, 0u32);
        taps_at(fx, step.0, pw, |x, wx| {
            across += plane[y * pw + x] as u32 * wx;
            weights += wx;
        });
        sum += across as u64 * wy as u64;
        all += weights as u64 * wy as u64;
    });
    ((sum + all / 2) / all.max(1)) as u8
}

/// The taps of a whole axis: for each output position its source samples and their weights.
struct AxisTaps {
    /// Where each position's begin in `at`, and the end.
    start: Vec<usize>,
    at: Vec<(usize, u32)>,
}

impl AxisTaps {
    /// `n_out` positions over the part `f0` to `f1` of `n_src` samples.
    fn new(n_out: usize, n_src: usize, f0: f64, f1: f64) -> AxisTaps {
        let (first, step) = (f0 * n_src as f64, axis_step(n_out, n_src, f0, f1));
        let mut t = AxisTaps {
            start: Vec::with_capacity(n_out + 1),
            at: Vec::new(),
        };
        for i in 0..n_out {
            t.start.push(t.at.len());
            let f = first + (i as f64 + 0.5) * step - 0.5;
            taps_at(f, step, n_src, |k, w| t.at.push((k, w)));
        }
        t.start.push(t.at.len());
        t
    }

    fn of(&self, i: usize) -> &[(usize, u32)] {
        &self.at[self.start[i]..self.start[i + 1]]
    }
}

/// How many of `n_src` samples each of `n_out` positions covers over the part `f0` to `f1`.
fn axis_step(n_out: usize, n_src: usize, f0: f64, f1: f64) -> f64 {
    (f1 - f0) * n_src as f64 / n_out.max(1) as f64
}

/// Taps for one axis of a plane nowhere averaged: for each output position, the first
/// source index and the weight (0–256) of the next ([`taps_at`]'s two).
fn taps(n_out: usize, n_src: usize, f0: f64, f1: f64) -> Vec<(usize, u32)> {
    let start = f0 * n_src as f64;
    let step = axis_step(n_out, n_src, f0, f1);
    (0..n_out)
        .map(|i| {
            let f = (start + (i as f64 + 0.5) * step - 0.5).clamp(0.0, (n_src - 1) as f64);
            (f.floor() as usize, ((f - f.floor()) * 256.0).round() as u32)
        })
        .collect()
}

/// The part `crop` (x0, y0, x1, y1 as fractions) of a `sw` × `sh` plane scaled to `dw` ×
/// `dh` with 8-bit weights: bilinear, and along an axis below half size the mean of the
/// samples covered ([`taps_at`]).
pub fn bilinear(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    crop: (f64, f64, f64, f64),
) -> Vec<u8> {
    bilinear_planes(&[(src, sw, sh, dw, dh)], crop)
        .pop()
        .expect("one plane")
}

/// How a plane of [`bilinear_planes`] is scaled.
enum Way {
    /// Two taps each way. Each source row is blended across once per band of output rows
    /// and kept while the rows below use it (an upscale reads each twice).
    Blended(Vec<(usize, u32)>, Vec<(usize, u32)>),
    /// Averaged along an axis or both: the source rows added down first, whole rows at a
    /// time (which vectorises), then across.
    Averaged(AxisTaps, AxisTaps),
}

/// The averaged rows of a plane `src`, `sw` wide: `lines` (each `dw` samples) from output
/// row `first` on.
fn averaged_rows(
    src: &[u8],
    sw: usize,
    (xt, yt): (&AxisTaps, &AxisTaps),
    first: usize,
    lines: std::slice::ChunksMut<'_, u8>,
) {
    // Only the columns the crop reads.
    let c0 = xt.at.iter().map(|t| t.0).min().unwrap_or(0);
    let c1 = xt.at.iter().map(|t| t.0 + 1).max().unwrap_or(0);
    let mut down = vec![0u32; c1 - c0];
    for (r, line) in lines.enumerate() {
        down.fill(0);
        let mut rows = 0u64;
        for &(y, w) in yt.of(first + r) {
            rows += w as u64;
            if w == 0 {
                continue;
            }
            // (At most 255 · 256: the product fits 16 bits.)
            for (d, &v) in down.iter_mut().zip(&src[y * sw + c0..y * sw + c1]) {
                *d += (v as u16 * w as u16) as u32;
            }
        }
        for (x, o) in line.iter_mut().enumerate() {
            let (mut sum, mut all) = (0u64, 0u64);
            for &(k, w) in xt.of(x) {
                sum += down[k - c0] as u64 * w as u64;
                all += w as u64;
            }
            let all = all * rows;
            *o = ((sum + all / 2) / all.max(1)) as u8;
        }
    }
}

/// [`bilinear`] for several planes of one picture (`(src, sw, sh, dw, dh)` each), their
/// bands all on the pool at once.
pub fn bilinear_planes(
    planes: &[(&[u8], usize, usize, usize, usize)],
    crop: (f64, f64, f64, f64),
) -> Vec<Vec<u8>> {
    struct Plan<'a> {
        src: &'a [u8],
        sw: usize,
        sh: usize,
        dw: usize,
        way: Way,
        band: usize,
    }
    let mut outs: Vec<Vec<u8>> = planes.iter().map(|p| vec![0u8; p.3 * p.4]).collect();
    let plans: Vec<Option<Plan>> = planes
        .iter()
        .map(|&(src, sw, sh, dw, dh)| {
            (sw > 0 && sh > 0 && dw > 0 && dh > 0 && src.len() >= sw * sh).then(|| {
                let across = axis_step(dw, sw, crop.0, crop.2);
                let down = axis_step(dh, sh, crop.1, crop.3);
                // About 64k samples a band: a thumbnail is one, a 4K plane about 130.
                let (way, row) = if !averaged((across, down)) {
                    let xt = taps(dw, sw, crop.0, crop.2);
                    (Way::Blended(xt, taps(dh, sh, crop.1, crop.3)), dw)
                } else {
                    let xt = AxisTaps::new(dw, sw, crop.0, crop.2);
                    let yt = AxisTaps::new(dh, sh, crop.1, crop.3);
                    // (An averaged row costs the source rows it reads, which vectorise.)
                    let read = (dw as f64 * across) as usize * yt.at.len().div_ceil(dh) / 4;
                    (Way::Averaged(xt, yt), read.max(dw))
                };
                Plan {
                    src,
                    sw,
                    sh,
                    dw,
                    way,
                    band: (65_536 / row).clamp(1, dh),
                }
            })
        })
        .collect();
    let mut jobs = Vec::new();
    for (pi, (out, plan)) in outs.iter_mut().zip(&plans).enumerate() {
        if let Some(pl) = plan {
            jobs.extend(
                out.chunks_mut(pl.band * pl.dw)
                    .enumerate()
                    .map(|(bi, rows)| (pi, bi, rows)),
            );
        }
    }
    crate::pool::for_each(jobs, |_, (pi, bi, rows)| {
        let Some(p) = &plans[pi] else { return };
        let (sw, dw) = (p.sw, p.dw);
        let (xt, yt) = match &p.way {
            Way::Blended(xt, yt) => (xt, yt),
            Way::Averaged(xt, yt) => {
                let first = bi * p.band;
                return averaged_rows(p.src, sw, (xt, yt), first, rows.chunks_mut(dw));
            }
        };
        let across = |y: usize, row: &mut [u16]| {
            let r = &p.src[y * sw..y * sw + sw];
            for (o, &(xa, wx)) in row.iter_mut().zip(xt) {
                let xb = (xa + 1).min(sw - 1);
                debug_assert!(xa < sw);
                // SAFETY: `taps` clamps every index below the source's width, `sw`.
                let (va, vb) = unsafe { (*r.get_unchecked(xa), *r.get_unchecked(xb)) };
                *o = (va as u32 * (256 - wx) + vb as u32 * wx) as u16;
            }
        };
        // The two source rows blended across, by index.
        let mut held: [(usize, Vec<u16>); 2] =
            [(usize::MAX, vec![0; dw]), (usize::MAX, vec![0; dw])];
        for (r, line) in rows.chunks_mut(dw).enumerate() {
            let (ya, wy) = yt[bi * p.band + r];
            let yb = (ya + 1).min(p.sh - 1);
            // Row `ya` in the first slot: the second holds it after a step down a row.
            if held[0].0 != ya {
                if held[1].0 == ya {
                    held.swap(0, 1);
                } else {
                    across(ya, &mut held[0].1);
                    held[0].0 = ya;
                }
            }
            // At the bottom edge both rows are the last.
            if yb != ya && held[1].0 != yb {
                across(yb, &mut held[1].1);
                held[1].0 = yb;
            }
            let (a, b) = (&held[0].1, if yb == ya { &held[0].1 } else { &held[1].1 });
            let (wa, wb) = (256 - wy, wy);
            for ((o, &t), &u) in line.iter_mut().zip(a).zip(b) {
                *o = ((t as u32 * wa + u as u32 * wb + 32768) >> 16) as u8;
            }
        }
    });
    outs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bilinear, sample by sample: down to half size the scaler must give the same bytes.
    fn reference(
        src: &[u8],
        sw: usize,
        sh: usize,
        dw: usize,
        dh: usize,
        c: (f64, f64, f64, f64),
    ) -> Vec<u8> {
        let (xt, yt) = (taps(dw, sw, c.0, c.2), taps(dh, sh, c.1, c.3));
        let mut out = Vec::with_capacity(dw * dh);
        for &(ya, wy) in &yt {
            let yb = (ya + 1).min(sh - 1);
            for &(xa, wx) in &xt {
                let xb = (xa + 1).min(sw - 1);
                let p = |y: usize, x: usize| src[y * sw + x] as u32;
                let top = p(ya, xa) * (256 - wx) + p(ya, xb) * wx;
                let bot = p(yb, xa) * (256 - wx) + p(yb, xb) * wx;
                out.push(((top * (256 - wy) + bot * wy + 32768) >> 16) as u8);
            }
        }
        out
    }

    #[test]
    fn bilinear_matches_the_sample_by_sample_blend() {
        let (sw, sh) = (97, 61);
        let src: Vec<u8> = (0..sw * sh).map(|i| (i * 37 % 251) as u8).collect();
        for (dw, dh, c) in [
            (300, 200, (0.0, 0.0, 1.0, 1.0)),
            (60, 40, (0.0, 0.0, 1.0, 1.0)),
            (49, 31, (0.0, 0.0, 1.0, 1.0)),
            (97, 61, (0.0, 0.0, 1.0, 1.0)),
            (128, 900, (0.25, 0.1, 0.75, 0.6)),
        ] {
            assert_eq!(
                bilinear(&src, sw, sh, dw, dh, c),
                reference(&src, sw, sh, dw, dh, c),
                "{dw}x{dh} {c:?}"
            );
        }
    }

    /// Where a camera's picture goes: whole even sizes at an even corner.
    #[test]
    fn a_picture_fits_a_camera_with_even_sides() {
        for (from, into, want) in [
            ((1920, 1080), (1280, 720), (0, 0, 1280, 720)),
            ((640, 480), (1920, 1080), (240, 0, 1440, 1080)),
            ((1920, 1080), (640, 480), (0, 60, 640, 360)),
            ((720, 576), (640, 480), (20, 0, 600, 480)),
            // 719.65 rows: the nearest even number, not the one below (718, and a line of
            // black that the program did not have).
            ((1366, 768), (1280, 720), (0, 0, 1280, 720)),
            // A third of a row: a pair of them, not nothing.
            ((2000, 1), (640, 480), (0, 238, 640, 2)),
            // No room.
            ((640, 480), (0, 0), (0, 0, 0, 0)),
        ] {
            let l = Letterbox::fit(from.0, from.1, into.0, into.1, 2);
            assert_eq!((l.x, l.y, l.w, l.h), want, "{from:?} in {into:?}");
        }
    }

    /// Far below half size: each sample the mean of all it covers, not of the two source
    /// samples at its middle (150 and 0 here).
    #[test]
    fn a_quarter_size_row() {
        let row = [0u8, 100, 200, 60, 255, 0, 0, 1];
        assert_eq!(bilinear(&row, 8, 1, 2, 1, (0.0, 0.0, 1.0, 1.0)), [90, 64]);
        // Half size: the means of pairs.
        assert_eq!(
            bilinear(&row, 8, 1, 4, 1, (0.0, 0.0, 1.0, 1.0)),
            [50, 130, 128, 1]
        );
    }

    /// Below half size, along one axis or both, with and without a crop: the planes' scaler
    /// and the one sample at a time give the same, a flat plane stays flat, and whole
    /// ratios are the blocks' means.
    #[test]
    fn below_half_size_every_sample_counts() {
        let (sw, sh) = (97usize, 61usize);
        let src: Vec<u8> = (0..sw * sh).map(|i| (i * 37 % 251) as u8).collect();
        let flat = vec![200u8; sw * sh];
        for (dw, dh, c) in [
            (40usize, 25usize, (0.0, 0.0, 1.0, 1.0)),
            // Averaged across only; down only.
            (20, 61, (0.0, 0.0, 1.0, 1.0)),
            (97, 9, (0.0, 0.0, 1.0, 1.0)),
            (11, 200, (0.0, 0.0, 1.0, 1.0)),
            (13, 7, (0.25, 0.1, 0.75, 0.6)),
            // More than the taps there are at most to a sample.
            (5, 3, (0.0, 0.0, 1.0, 1.0)),
            (1, 1, (0.0, 0.0, 1.0, 1.0)),
        ] {
            let got = bilinear(&src, sw, sh, dw, dh, c);
            let step = (axis_step(dw, sw, c.0, c.2), axis_step(dh, sh, c.1, c.3));
            for (i, &v) in got.iter().enumerate() {
                let at = |k: usize, step: f64, from: f64| from + (k as f64 + 0.5) * step - 0.5;
                let f = (
                    at(i % dw, step.0, c.0 * sw as f64),
                    at(i / dw, step.1, c.1 * sh as f64),
                );
                let want = sample_at(&src, (sw, sh), f, step);
                assert_eq!(v, want, "{dw}x{dh} {c:?} sample {i}");
            }
            let same = bilinear(&flat, sw, sh, dw, dh, c);
            assert!(same.iter().all(|&v| v == 200), "{dw}x{dh} {c:?}");
        }
        // 96 × 54 to a third and a sixth: as the area scaler's blocks.
        let p = Plane {
            width: 96,
            height: 54,
            data: (0..96 * 54).map(|i| (i * 37 % 251) as u8).collect(),
        };
        for (dw, dh) in [(32, 18), (16, 9)] {
            assert_eq!(
                bilinear(&p.data, 96, 54, dw, dh, (0.0, 0.0, 1.0, 1.0)),
                area(&p, dw, dh).data
            );
        }
    }

    /// Lines a sample wide, every fourth one white, moving a sample at a time: the
    /// quarter-size picture stays the same grey (it went from black to half white and back).
    #[test]
    fn fine_lines_do_not_shimmer() {
        for shift in 0..4 {
            let row: Vec<u8> = (0..64)
                .map(|x| if (x + shift) % 4 == 0 { 240 } else { 0 })
                .collect();
            let small = bilinear(&row, 64, 1, 16, 1, (0.0, 0.0, 1.0, 1.0));
            assert_eq!(small, [60; 16], "moved by {shift}");
        }
    }

    /// The shaders' limits are the CPU's.
    #[test]
    fn the_shaders_taps_have_the_same_limits() {
        assert!(TAPS_WGSL.contains(&format!("return step > {AVERAGED_ABOVE:?};")));
        assert!(TAPS_WGSL.contains(&format!("if step > {TAPS_MOST}.0 {{")));
        assert!(TAPS_WGSL.contains(&format!("return Taps({TAPS_MOST}u,")));
    }

    /// Sizes inside a limit: shape kept, never larger, even, the smallest side as asked.
    #[test]
    fn sizes_inside_a_limit() {
        for (size, max, least, want) in [
            ((3840, 2160), Some((1920, 1080)), 2, (1920, 1080)),
            ((1080, 1920), Some((1920, 1080)), 16, (608, 1080)),
            ((100, 8), Some((50, 50)), 2, (50, 4)),
            ((100, 8), Some((50, 50)), 16, (50, 16)),
            ((1281, 721), Some((1920, 1080)), 2, (1280, 720)),
            ((721, 481), Some((0, 0)), 2, (720, 480)),
            ((721, 481), None, 2, (720, 480)),
            ((1, 1), None, 0, (0, 0)),
            ((1, 1), None, 2, (2, 2)),
        ] {
            assert_eq!(
                fit_within(size, max, least),
                want,
                "{size:?} {max:?} {least}"
            );
        }
    }

    /// Whole-number factors: each sample the rounded mean of its block, as summed one
    /// block at a time.
    #[test]
    fn area_blocks_give_each_blocks_mean() {
        let mut seed = 1u32;
        for (w, h, nw, nh) in [
            (96, 54, 16, 9),
            (3840, 64, 640, 32),
            (1920, 48, 640, 16),
            (50, 30, 7, 4),
        ] {
            let data: Vec<u8> = (0..w * h)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (seed >> 16) as u8
                })
                .collect();
            let p = Plane {
                width: w,
                height: h,
                data,
            };
            let got = area_blocks(&p, nw, nh);
            let (fx, fy) = (w / nw, h / nh);
            let n = (fx * fy) as u32;
            for y in 0..nh {
                for x in 0..nw {
                    let s: u32 = (0..fy)
                        .flat_map(|j| (0..fx).map(move |i| (x * fx + i, y * fy + j)))
                        .map(|(sx, sy)| p.data[sy * w + sx] as u32)
                        .sum();
                    assert_eq!(
                        got.data[y * nw + x],
                        ((s + n / 2) / n) as u8,
                        "{w}x{h} → {nw}x{nh} at {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn area_averages_areas() {
        let p = Plane {
            width: 4,
            height: 2,
            data: vec![0, 10, 20, 30, 40, 50, 60, 70],
        };
        // 2:1 both ways: the mean of each 2x2 block.
        assert_eq!(area(&p, 2, 1).data, [25, 45]);
        // 4 → 3 columns: thirds overlap (0·¾+10·¼ = 2.5 → 3, 10·½+20·½ = 15, ...).
        let row = Plane {
            width: 4,
            height: 1,
            data: vec![0, 10, 20, 30],
        };
        assert_eq!(area(&row, 3, 1).data, [3, 15, 28]);
        let flat = Plane {
            width: 1920,
            height: 1080,
            data: vec![200; 1920 * 1080],
        };
        assert!(area(&flat, 640, 360).data.iter().all(|&v| v == 200));
    }

    /// 16-bit samples are averaged as 8-bit ones are, with their low bits kept: an 8-bit
    /// picture scaled in 16 bits and rounded is the one scaled in 8, to a level, white and
    /// black included.
    #[test]
    fn sixteen_bits_are_averaged_as_eight_are() {
        let row = Plane16 {
            width: 4,
            height: 1,
            data: vec![0, 10, 20, 30],
        };
        assert_eq!(area16(&row, 3, 1).data, [3, 15, 28]);
        let flat = |v: u16| Plane16 {
            width: 64,
            height: 36,
            data: vec![v; 64 * 36],
        };
        for v in [0, 1, 0x8001, 0xffff] {
            assert!(area16(&flat(v), 48, 20).data.iter().all(|&o| o == v));
        }
        let (w, h) = (96, 54);
        let p = Plane {
            width: w,
            height: h,
            data: (0..w * h).map(|i| (i * 37 % 251) as u8).collect(),
        };
        let wide = Plane16 {
            width: w,
            height: h,
            data: p.data.iter().map(|&v| u16::from(v) << 8).collect(),
        };
        for (nw, nh) in [(64, 36), (48, 27), (50, 30)] {
            let (a, b) = (area(&p, nw, nh), area16(&wide, nw, nh).to_8bit());
            assert_eq!((b.width, b.height), (nw, nh));
            assert!(a.data.iter().zip(&b.data).all(|(a, b)| a.abs_diff(*b) <= 1));
        }
    }

    /// Whole-number ratios take the blocks' means: the same as the weighted passes, to
    /// within their rounding.
    #[test]
    fn whole_ratios_are_block_means() {
        let (w, h) = (96, 54);
        let p = Plane {
            width: w,
            height: h,
            data: (0..w * h).map(|i| (i * 37 % 251) as u8).collect(),
        };
        for (nw, nh) in [(48, 27), (16, 9), (32, 18), (96, 54)] {
            let fast = area(&p, nw, nh);
            let (fx, fy) = (w / nw, h / nh);
            for y in 0..nh {
                for x in 0..nw {
                    let mut s = 0u32;
                    for sy in y * fy..(y + 1) * fy {
                        for sx in x * fx..(x + 1) * fx {
                            s += p.data[sy * w + sx] as u32;
                        }
                    }
                    let n = (fx * fy) as f64;
                    let want = (s as f64 / n).round();
                    let got = fast.data[y * nw + x] as f64;
                    assert!(
                        (got - want).abs() <= 0.5,
                        "{nw}x{nh} ({x},{y}): {got} {want}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod speed {
    /// The area scaler on a 1080p luma plane, to an exact quarter and to a multiview
    /// tile's size (`--release --ignored --nocapture`).
    #[test]
    #[ignore = "timing"]
    fn area_speed() {
        let p = crate::shq::Plane {
            width: 1920,
            height: 1080,
            data: (0..1920 * 1080).map(|i| (i % 251) as u8).collect(),
        };
        for (w, h) in [(480usize, 270usize), (476, 268), (640, 360), (636, 358)] {
            let t = std::time::Instant::now();
            for _ in 0..30 {
                std::hint::black_box(super::area(&p, w, h));
            }
            eprintln!(
                "1080p luma -> {w}x{h}: {:.2} ms",
                t.elapsed().as_secs_f64() * 1000.0 / 30.0
            );
        }
    }
}
