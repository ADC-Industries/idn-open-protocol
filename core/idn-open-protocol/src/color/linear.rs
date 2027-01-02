//! Linear light, for mixing pictures: from any picture's Y'CbCr into it and back. The one copy
//! of the sums: exactly here in `f64`, which is what tests hold a shader to, and as the text
//! shaders start with ([`wgsl`]).
//!
//! The working space ([`Space`]): light as a screen shows it, 1.0 the SDR white, the colour
//! multiplied by alpha, in the program's own primaries. An SDR picture's light is its signal to
//! the power 2.4 (BT.1886); a PQ or HLG one's is its nits over [`ColorConfig::sdr_white_nits`],
//! HLG as on a 1000 nit display. Half the light of white on black is half here, where half the
//! signal is about a fifth of the light.
//!
//! **Nothing is cut off on the way in.** Samples below black, above white, or of a colour the
//! primaries don't have give light below 0 or above 1, and come back as they were: a power is
//! taken of the size and the sign put back. Light is kept in half floats (`rgba16float`), whose
//! steps are finer than the samples' nearly everywhere: every 8-bit and 10-bit grey in legal
//! range comes back as it went in.
//!
//! **Chroma.** Unscaled, a chroma sample counts for each pixel it covers, and on the way out is
//! the mean of those pixels' chroma: each undoes the other, so a picture that goes in and out
//! again is unchanged, and nothing moves when a dissolve starts. A picture about to be scaled has
//! its chroma interpolated instead ([`picture_in`]'s `smooth`). With alpha, the mean is weighted
//! by it: a pixel that isn't there gives no colour to its neighbour.
//!
//! **8 bits out** are dithered in a fixed 8 × 8 pattern ([`threshold`]), so a slow ramp out of a
//! dissolve has no bands. A value close to a whole step ([`DITHER`]) is that step whatever the
//! pattern says: what came in as 8 bits goes out as it came.
//!
//! **HDR for SDR** is tone-mapped ([`tone_mapped`]): on the way in, an HDR picture in an SDR
//! program; on the way out, an HDR program's SDR copy. That copy comes from the same mix.

use super::transfer::{
    HLG_A, HLG_B, HLG_C, HLG_OOTF_POWER, HLG_PEAK, KB_2020, KR_2020, M709_2020, PQ_C1, PQ_C2,
    PQ_C3, PQ_M1, PQ_M2,
};
use super::{AlphaMode, ColorConfig, Primaries, Transfer};
use crate::picture::{Depth, PictureDesc};

/// The power from an SDR signal to its light (BT.1886), as the conversion to HDR takes it.
pub const SDR_GAMMA: f64 = 2.4;
/// The most light kept, either side of 0: a half float's largest number.
pub const LIGHT_KEPT: f64 = 65504.0;
/// PQ signals are taken up to this, either side of 0 (1.0 is 10000 nits; a sample above legal
/// range can say more): the curve goes to infinity a little further on.
pub const PQ_SIGNAL_MOST: f64 = 1.55;
/// How much of a step the dither of 8-bit samples spreads over. Less than all of it: a value
/// within (1 − this) / 2 of a whole step is always that step, which is more than half floats
/// lose of a sample.
pub const DITHER: f64 = 0.55;

/// The space pictures are mixed in: linear light in these primaries, with or without room for
/// HDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// The program's own primaries.
    pub primaries: Primaries,
    /// An HDR program: light above the SDR white is meant. Without it, HDR pictures are
    /// tone-mapped on their way in.
    pub hdr: bool,
}

impl Space {
    /// The space of a program in these colours.
    pub fn of(program: &ColorConfig) -> Self {
        Space {
            primaries: program.primaries,
            hdr: program.transfer != Transfer::Sdr,
        }
    }

    /// Whether a picture in these colours is tone-mapped on its way in.
    pub fn tones_in(&self, picture: &ColorConfig) -> bool {
        !self.hdr && picture.transfer != Transfer::Sdr
    }

    /// Whether a picture made in these colours is tone-mapped on its way out.
    pub fn tones_out(&self, picture: &ColorConfig) -> bool {
        self.hdr && picture.transfer == Transfer::Sdr
    }
}

/// How light above the SDR white is brought under it. By default it is cut off there, so that
/// SDR pictures and graphics in an HDR program are the same in its SDR copy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shoulder {
    /// Light up to here stays as it is (0 to 1, 1.0 the SDR white). Below 1 the brightest part
    /// of SDR pictures is dimmed too, to make room.
    pub knee: f32,
    /// The light that becomes white; more is cut off. 1000 nits by default.
    pub peak: f32,
}

impl Default for Shoulder {
    fn default() -> Self {
        Shoulder {
            knee: 1.0,
            peak: (HLG_PEAK / 203.0) as f32,
        }
    }
}

/// The transfer as the shader text has it: 0 SDR, 1 PQ, 2 HLG.
pub fn transfer_code(t: Transfer) -> u32 {
    match t {
        Transfer::Sdr => 0,
        Transfer::Pq => 1,
        Transfer::Hlg => 2,
    }
}

/// The change of primaries as the shader text has it: 0 none, 1 BT.709 to BT.2020, 2 back.
pub fn primaries_code(from: Primaries, to: Primaries) -> u32 {
    match (from, to) {
        (Primaries::Bt709, Primaries::Bt2020) => 1,
        (Primaries::Bt2020, Primaries::Bt709) => 2,
        _ => 0,
    }
}

/// `v` to the power `p`, its sign kept.
fn signed_pow(v: f64, p: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v.abs().powf(p).copysign(v)
    }
}

/// A luminance on BT.2020's weights.
fn luminance([r, g, b]: [f64; 3]) -> f64 {
    KR_2020 * r + (1.0 - KR_2020 - KB_2020) * g + KB_2020 * b
}

/// The size of a luminance to the power `p`, none for none.
fn gain(y: f64, p: f64) -> f64 {
    if y == 0.0 { 0.0 } else { y.abs().powf(p) }
}

/// Non-linear R'G'B' (0 to 1, and beyond) → light, 1.0 the SDR white, which is `white` nits
/// for PQ and HLG.
pub fn to_light(signal: [f64; 3], transfer: Transfer, white: f64) -> [f64; 3] {
    let light = match transfer {
        Transfer::Sdr => signal.map(|v| signed_pow(v, SDR_GAMMA)),
        Transfer::Pq => signal.map(|v| {
            let p = signed_pow(v.abs().min(PQ_SIGNAL_MOST), 1.0 / PQ_M2);
            let y = signed_pow((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p), 1.0 / PQ_M1);
            (y * 10000.0 / white).copysign(v)
        }),
        Transfer::Hlg => {
            let scene = signal.map(|v| {
                let m = v.abs();
                let e = if m <= 0.5 {
                    m * m / 3.0
                } else {
                    (((m - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
                };
                e.copysign(v)
            });
            let k = gain(luminance(scene), HLG_OOTF_POWER) * HLG_PEAK / white;
            scene.map(|v| v * k)
        }
    };
    light.map(|v| v.clamp(-LIGHT_KEPT, LIGHT_KEPT))
}

/// The other way from [`to_light`].
pub fn from_light(light: [f64; 3], transfer: Transfer, white: f64) -> [f64; 3] {
    match transfer {
        Transfer::Sdr => light.map(|v| signed_pow(v, 1.0 / SDR_GAMMA)),
        Transfer::Pq => light.map(|v| {
            if v == 0.0 {
                return 0.0;
            }
            let y = (v.abs() * white / 10000.0).powf(PQ_M1);
            ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y))
                .powf(PQ_M2)
                .copysign(v)
        }),
        Transfer::Hlg => {
            let shown = light.map(|v| v * white / HLG_PEAK);
            let k = gain(luminance(shown), -HLG_OOTF_POWER / (1.0 + HLG_OOTF_POWER));
            shown.map(|v| {
                let e = (v * k).abs();
                let s = if e <= 1.0 / 12.0 {
                    (3.0 * e).sqrt()
                } else {
                    HLG_A * (12.0 * e - HLG_B).ln() + HLG_C
                };
                s.copysign(v)
            })
        }
    }
}

/// BT.2020 → BT.709 primaries, linear light: what undoes [`M709_2020`] exactly (the tone map's
/// own matrix, `transfer::m2020_709`, is rounded).
pub fn m2020_709() -> [[f64; 3]; 3] {
    let m = M709_2020;
    // Each entry the cofactor across from it, over the determinant.
    let c = |i: usize, j: usize| {
        let (a, b) = ((j + 1) % 3, (j + 2) % 3);
        let (d, e) = ((i + 1) % 3, (i + 2) % 3);
        m[a][d] * m[b][e] - m[a][e] * m[b][d]
    };
    let det = m[0][0] * c(0, 0) + m[0][1] * c(1, 0) + m[0][2] * c(2, 0);
    std::array::from_fn(|i| std::array::from_fn(|j| c(i, j) / det))
}

/// Light in other primaries.
pub fn in_primaries(light: [f64; 3], from: Primaries, to: Primaries) -> [f64; 3] {
    let m = match primaries_code(from, to) {
        1 => M709_2020,
        2 => m2020_709(),
        _ => return light,
    };
    m.map(|r| r[0] * light[0] + r[1] * light[1] + r[2] * light[2])
}

/// Light brought within 0 to 1 for an SDR picture: up to the shoulder's knee as it is, from there
/// to its peak bent under white, smoothly and all three channels by the same factor (the hue
/// stays), the rest cut off.
pub fn tone_mapped(light: [f64; 3], shoulder: Shoulder) -> [f64; 3] {
    let (knee, peak) = (f64::from(shoulder.knee), f64::from(shoulder.peak));
    let most = light[0].max(light[1]).max(light[2]);
    let k = if knee < 1.0 && peak > 1.0 && most > knee.max(0.0) {
        let knee = knee.max(0.0);
        let x = (most - knee) / (1.0 - knee);
        let p = (peak - knee) / (1.0 - knee);
        (knee + (1.0 - knee) * (x * (1.0 + x / (p * p)) / (1.0 + x)).min(1.0)) / most
    } else {
        1.0
    };
    light.map(|v| (v * k).clamp(0.0, 1.0))
}

/// One pixel into the working space: Y', Cb and Cr in 8-bit levels (0 to 255, with fractions)
/// and its alpha (0 to 1), in the colours `color`. The colour comes out multiplied by alpha.
pub fn pixel_in(
    [y, cb, cr]: [f64; 3],
    alpha: f64,
    color: &ColorConfig,
    space: Space,
    shoulder: Shoulder,
) -> [f64; 4] {
    if alpha <= 0.0 {
        return [0.0; 4];
    }
    let t = color.rgb_terms(1.0);
    let l = (y - t.black) * t.y;
    let (b, r) = (cb - 128.0, cr - 128.0);
    let mut signal = [l + t.cr_r * r, l + t.cb_g * b + t.cr_g * r, l + t.cb_b * b];
    if color.wire_alpha == AlphaMode::Premultiplied {
        signal = signal.map(|v| v / alpha);
    }
    let light = to_light(signal, color.transfer, f64::from(color.sdr_white_nits));
    let mut light = in_primaries(light, color.primaries, space.primaries);
    if space.tones_in(color) {
        light = tone_mapped(light, shoulder);
    }
    let [r, g, b] = light.map(|v| v.clamp(-LIGHT_KEPT, LIGHT_KEPT) * alpha);
    [r, g, b, alpha]
}

/// The other way from [`pixel_in`]: Y', Cb and Cr in 8-bit levels, not rounded, and alpha. A
/// picture without alpha (`keyed` false) shows the mix as it is over black.
pub fn pixel_out(
    [r, g, b, a]: [f64; 4],
    keyed: bool,
    color: &ColorConfig,
    space: Space,
    shoulder: Shoulder,
) -> ([f64; 3], f64) {
    let a = if keyed { a } else { 1.0 };
    let mut light = if a > 0.0 {
        [r / a, g / a, b / a]
    } else {
        [0.0; 3]
    };
    light = in_primaries(light, space.primaries, color.primaries);
    if space.tones_out(color) {
        light = tone_mapped(light, shoulder);
    }
    let alpha = a.clamp(0.0, 1.0);
    let mut signal = from_light(light, color.transfer, f64::from(color.sdr_white_nits));
    if color.wire_alpha == AlphaMode::Premultiplied {
        signal = signal.map(|v| v * alpha);
    }
    let o = OutTerms::of(color);
    let y = o.kr * signal[0] + (1.0 - o.kr - o.kb) * signal[1] + o.kb * signal[2];
    let cb = (signal[2] - y) / (2.0 * (1.0 - o.kb));
    let cr = (signal[0] - y) / (2.0 * (1.0 - o.kr));
    (
        [
            o.black + o.luma * y,
            128.0 + o.chroma * cb,
            128.0 + o.chroma * cr,
        ],
        alpha,
    )
}

/// What [`pixel_out`] and the shaders need of a [`ColorConfig`] to make samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutTerms {
    /// Luma's weight of red.
    pub kr: f64,
    /// And of blue.
    pub kb: f64,
    /// Black's level.
    pub black: f64,
    /// Levels from black to white.
    pub luma: f64,
    /// Levels chroma spans.
    pub chroma: f64,
}

impl OutTerms {
    /// Those of `color`.
    pub fn of(color: &ColorConfig) -> Self {
        let (kr, kb) = color.matrix.kr_kb();
        let (black, luma, chroma) = if color.limited {
            (16.0, 219.0, 224.0)
        } else {
            (0.0, 255.0, 255.0)
        };
        OutTerms {
            kr,
            kb,
            black,
            luma,
            chroma,
        }
    }
}

/// What is added to a sample at (`x`, `y`) of its plane before its fraction is cut off: an 8 × 8
/// pattern of 64 different values round a half.
pub fn threshold(x: usize, y: usize) -> f64 {
    let a = x ^ y;
    let v = ((a & 1) << 5)
        | ((y & 1) << 4)
        | ((a & 2) << 2)
        | ((y & 2) << 1)
        | ((a & 4) >> 1)
        | ((y & 4) >> 2);
    0.5 + DITHER * ((v as f64 + 0.5) / 64.0 - 0.5)
}

/// A colour sample's level in 16-bit words, as [`Depth`] has them: rounded at 16 bits,
/// dithered at 8 (and then given as `v << 8`).
fn word(level: f64, depth: Depth, x: usize, y: usize) -> u16 {
    match depth {
        Depth::Eight => ((level + threshold(x, y)).floor().clamp(0.0, 255.0) as u16) << 8,
        Depth::Sixteen => (level * 256.0).round().clamp(0.0, 65535.0) as u16,
    }
}

/// An alpha sample (0 to 1) likewise, never dithered.
fn alpha_word(alpha: f64, depth: Depth) -> u16 {
    match depth {
        Depth::Eight => ((alpha * 255.0).round() as u16) << 8,
        Depth::Sixteen => (alpha * 255.0 * 256.0).round() as u16,
    }
}

/// Whether a picture's alpha counts: it has a plane of it, and that isn't to be ignored.
pub fn keyed(desc: &PictureDesc) -> bool {
    desc.layout.has_alpha() && desc.color.wire_alpha != AlphaMode::Opaque
}

/// Pixels to a chroma sample of `desc`, across and down.
pub fn chroma_step(desc: &PictureDesc) -> (u32, u32) {
    let c = desc.plane_sizes()[1];
    (
        if c.0 < desc.width { 2 } else { 1 },
        if c.1 < desc.height { 2 } else { 1 },
    )
}

/// A whole picture into the working space, pixel by pixel, row by row: the reference a shader is
/// held to, not a fast way. `planes` are packed 16-bit words, an 8-bit picture's `v` as `v << 8`
/// (what `GpuPicture::read_planes16_kept` gives); `smooth` interpolates chroma, for a picture
/// about to be scaled.
pub fn picture_in(
    desc: &PictureDesc,
    planes: &[Vec<u16>],
    space: Space,
    shoulder: Shoulder,
    smooth: bool,
) -> Vec<[f64; 4]> {
    let (w, h) = (desc.width as usize, desc.height as usize);
    let (cw, ch) = desc.plane_sizes()[1];
    let (cw, ch) = (cw as usize, ch as usize);
    let (sx, sy) = chroma_step(desc);
    let (sx, sy) = (sx as usize, sy as usize);
    let level = |v: u16| f64::from(v) / 256.0;
    // The two samples either side of a pixel, and how far it is towards the second.
    let near = |at: usize, step: usize, n: usize| {
        if !smooth {
            let k = (at / step).min(n - 1);
            return (k, k, 0.0);
        }
        let f = ((at as f64 + 0.5) / step as f64 - 0.5).clamp(0.0, (n - 1) as f64);
        let k = f.floor() as usize;
        (k, (k + 1).min(n - 1), f - f.floor())
    };
    let keyed = keyed(desc);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let (ya, yb, fy) = near(y, sy, ch);
        for x in 0..w {
            let (xa, xb, fx) = near(x, sx, cw);
            let chroma = |k: usize| {
                let at = |i: usize, j: usize| level(planes[k][j * cw + i]);
                let top = at(xa, ya) + (at(xb, ya) - at(xa, ya)) * fx;
                let low = at(xa, yb) + (at(xb, yb) - at(xa, yb)) * fx;
                top + (low - top) * fy
            };
            let alpha = if keyed {
                (level(planes[3][y * w + x]) / 255.0).min(1.0)
            } else {
                1.0
            };
            let ycc = [level(planes[0][y * w + x]), chroma(1), chroma(2)];
            out.push(pixel_in(ycc, alpha, &desc.color, space, shoulder));
        }
    }
    out
}

/// The other way from [`picture_in`]: the picture `desc` says, made from the working space.
pub fn picture_out(
    desc: &PictureDesc,
    light: &[[f64; 4]],
    space: Space,
    shoulder: Shoulder,
) -> Vec<Vec<u16>> {
    let (w, h) = (desc.width as usize, desc.height as usize);
    let (cw, ch) = desc.plane_sizes()[1];
    let (cw, ch) = (cw as usize, ch as usize);
    let (sx, sy) = chroma_step(desc);
    let (sx, sy) = (sx as usize, sy as usize);
    let keyed = keyed(desc);
    let mut luma = Vec::with_capacity(w * h);
    let mut alphas = Vec::with_capacity(w * h);
    // Cb, Cr and their weight, a chroma sample each.
    let mut sums = vec![[0.0f64; 3]; cw * ch];
    for (k, &p) in light.iter().take(w * h).enumerate() {
        let (x, y) = (k % w, k / w);
        let ([l, cb, cr], a) = pixel_out(p, keyed, &desc.color, space, shoulder);
        luma.push(word(l, desc.depth, x, y));
        alphas.push(alpha_word(a, desc.depth));
        let s = &mut sums[(y / sy) * cw + x / sx];
        for (s, v) in s.iter_mut().zip([cb * a, cr * a, a]) {
            *s += v;
        }
    }
    let chroma = |which: usize| -> Vec<u16> {
        sums.iter()
            .enumerate()
            .map(|(k, s)| {
                let v = if s[2] > 0.0 { s[which] / s[2] } else { 128.0 };
                word(v, desc.depth, k % cw, k / cw)
            })
            .collect()
    };
    let mut planes = vec![luma, chroma(0), chroma(1)];
    if desc.layout.has_alpha() {
        planes.push(alphas);
    }
    planes
}

/// The sums above as WGSL, for a shader to start with (it has `transfer::wgsl`'s constants in
/// front): `to_light` and `from_light` (their transfer as [`transfer_code`] says),
/// `in_primaries` ([`primaries_code`]), `tone_mapped`, `threshold` and `kept`. No bindings.
pub fn wgsl() -> String {
    let m = m2020_709();
    let row = |r: [f64; 3]| format!("vec3<f32>({:?}, {:?}, {:?})", r[0], r[1], r[2]);
    format!(
        "{}const SDR_GAMMA: f32 = {SDR_GAMMA:?};\nconst LIGHT_KEPT: f32 = {LIGHT_KEPT:?};\n\
         const PQ_SIGNAL_MOST: f32 = {PQ_SIGNAL_MOST:?};\nconst DITHER: f32 = {DITHER:?};\n\
         const M2020_709_R0: vec3<f32> = {};\nconst M2020_709_R1: vec3<f32> = {};\n\
         const M2020_709_R2: vec3<f32> = {};\n{LINEAR_WGSL}",
        super::transfer::wgsl(),
        row(m[0]),
        row(m[1]),
        row(m[2]),
    )
}

const LINEAR_WGSL: &str = r#"
// (idn_open_protocol::color::linear, the same sums in f32.)

// Within what a half float holds.
fn kept(v: vec3<f32>) -> vec3<f32> {
    return clamp(v, vec3<f32>(-LIGHT_KEPT), vec3<f32>(LIGHT_KEPT));
}

// v^p of the size, the sign kept (0 for 0: pow's own result there is undefined).
fn signed_pow(v: vec3<f32>, p: f32) -> vec3<f32> {
    let m = abs(v);
    return sign(v) * select(vec3<f32>(0.0), pow(m, vec3<f32>(p)), m > vec3<f32>(0.0));
}

// The size of a luminance to the power p, none for none.
fn luminance_gain(y: f32, p: f32) -> f32 {
    let m = abs(y);
    return select(0.0, pow(m, p), m > 0.0);
}

const LUMINANCE: vec3<f32> = vec3<f32>(KR, 1.0 - KR - KB, KB);

// Non-linear R'G'B' → light, 1.0 the SDR white (`white` nits). Transfer: 0 SDR, 1 PQ, 2 HLG.
fn to_light(signal: vec3<f32>, code: u32, white: f32) -> vec3<f32> {
    if code == 1u {
        let p = signed_pow(min(abs(signal), vec3<f32>(PQ_SIGNAL_MOST)), 1.0 / PQ_M2);
        let y = max(p - vec3<f32>(PQ_C1), vec3<f32>(0.0)) / (vec3<f32>(PQ_C2) - PQ_C3 * p);
        return kept(sign(signal) * signed_pow(y, 1.0 / PQ_M1) * (10000.0 / white));
    }
    if code == 2u {
        let m = abs(signal);
        let high = (exp((m - vec3<f32>(HLG_C)) / HLG_A) + vec3<f32>(HLG_B)) / 12.0;
        let scene = sign(signal) * select(high, m * m / 3.0, m <= vec3<f32>(0.5));
        let k = luminance_gain(dot(LUMINANCE, scene), HLG_OOTF_POWER) * HLG_PEAK / white;
        return kept(scene * k);
    }
    return kept(signed_pow(signal, SDR_GAMMA));
}

// The other way.
fn from_light(light: vec3<f32>, code: u32, white: f32) -> vec3<f32> {
    if code == 1u {
        let y = signed_pow(abs(light) * (white / 10000.0), PQ_M1);
        let v = (vec3<f32>(PQ_C1) + PQ_C2 * y) / (vec3<f32>(1.0) + PQ_C3 * y);
        return sign(light) * pow(v, vec3<f32>(PQ_M2));
    }
    if code == 2u {
        let shown = light * (white / HLG_PEAK);
        let k = luminance_gain(dot(LUMINANCE, shown), -HLG_OOTF_POWER / (1.0 + HLG_OOTF_POWER));
        let e = abs(shown * k);
        let high = HLG_A * log(max(12.0 * e - vec3<f32>(HLG_B), vec3<f32>(0.1))) + vec3<f32>(HLG_C);
        return sign(shown) * select(high, sqrt(3.0 * e), e <= vec3<f32>(1.0 / 12.0));
    }
    return signed_pow(light, 1.0 / SDR_GAMMA);
}

// Other primaries: 0 as they are, 1 BT.709 → BT.2020, 2 back.
fn in_primaries(l: vec3<f32>, code: u32) -> vec3<f32> {
    if code == 1u {
        return vec3<f32>(dot(M709_2020_R0, l), dot(M709_2020_R1, l), dot(M709_2020_R2, l));
    }
    if code == 2u {
        return vec3<f32>(dot(M2020_709_R0, l), dot(M2020_709_R1, l), dot(M2020_709_R2, l));
    }
    return l;
}

// Light brought within 0–1 for SDR: as it is up to `knee`, bent under white up to `peak`.
fn tone_mapped(l: vec3<f32>, knee_at: f32, peak: f32) -> vec3<f32> {
    let knee = max(knee_at, 0.0);
    let most = max(l.x, max(l.y, l.z));
    var k = 1.0;
    if knee < 1.0 && peak > 1.0 && most > knee {
        let x = (most - knee) / (1.0 - knee);
        let p = (peak - knee) / (1.0 - knee);
        k = (knee + (1.0 - knee) * min(x * (1.0 + x / (p * p)) / (1.0 + x), 1.0)) / most;
    }
    return clamp(l * k, vec3<f32>(0.0), vec3<f32>(1.0));
}

// What a sample at (x, y) of its plane gets added before its fraction is cut off.
fn threshold(x: u32, y: u32) -> f32 {
    let a = x ^ y;
    let v = ((a & 1u) << 5u) | ((y & 1u) << 4u) | ((a & 2u) << 2u)
        | ((y & 2u) << 1u) | ((a & 4u) >> 1u) | ((y & 4u) >> 2u);
    return 0.5 + DITHER * ((f32(v) + 0.5) / 64.0 - 0.5);
}
"#;

#[cfg(test)]
mod tests {
    use super::super::Matrix;
    use super::*;
    use crate::shq::Fourcc;

    const SDR: Space = Space {
        primaries: Primaries::Bt709,
        hdr: false,
    };
    const HDR: Space = Space {
        primaries: Primaries::Bt2020,
        hdr: true,
    };

    fn hdr(transfer: Transfer) -> ColorConfig {
        ColorConfig {
            matrix: Matrix::Bt2020,
            transfer,
            primaries: Primaries::Bt2020,
            ..Default::default()
        }
    }

    /// The nearest half float.
    fn half(v: f64) -> f64 {
        if v == 0.0 {
            return 0.0;
        }
        let e = (v.abs().log2().floor() as i32).max(-14);
        let step = 2f64.powi(e - 10);
        (v / step).round_ties_even() * step
    }

    fn halves(p: [f64; 4]) -> [f64; 4] {
        p.map(half)
    }

    /// One opaque pixel in and out again through half floats, in the same colours.
    fn there_and_back(ycc: [f64; 3], color: &ColorConfig, space: Space) -> [f64; 3] {
        let p = halves(pixel_in(ycc, 1.0, color, space, Shoulder::default()));
        pixel_out(p, false, color, space, Shoulder::default()).0
    }

    /// A grey's luma level after a mix of light.
    fn grey(light: f64, color: &ColorConfig, space: Space) -> f64 {
        let p = [light, light, light, 1.0];
        pixel_out(p, false, color, space, Shoulder::default()).0[0]
    }

    /// Numbers with no order to them, the same each time.
    fn numbers() -> impl FnMut() -> u32 {
        let mut s = 0x2545_f491u32;
        move || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            s >> 8
        }
    }

    /// Half the light of white is 180 in SDR (half the signal would be 126) and, of SDR white in
    /// a PQ program, 510 in 10 bits (white itself is 573).
    #[test]
    fn half_of_white_is_half_the_light() {
        let sdr = ColorConfig::default();
        assert_eq!(grey(0.5, &sdr, SDR).round(), 180.0);
        assert_eq!(grey(1.0, &sdr, SDR).round(), 235.0);
        let pq = hdr(Transfer::Pq);
        assert_eq!((grey(0.5, &pq, HDR) * 4.0).round(), 510.0);
        assert_eq!((grey(1.0, &pq, HDR) * 4.0).round(), 573.0);
        // HLG's reference white is 75 % of the signal.
        let hlg = grey(1.0, &hdr(Transfer::Hlg), HDR) * 4.0;
        assert!((hlg - 721.0).abs() < 1.0, "{hlg}");
    }

    /// Lines of black and white a pixel wide, two pixels made one, are the same grey.
    #[test]
    fn fine_lines_made_smaller_keep_their_light() {
        let desc = PictureDesc::eight(Fourcc::Shq2, 8, 1);
        let y: Vec<u16> = (0..8).map(|x| [16u16, 235][x % 2] << 8).collect();
        let planes = [y, vec![128 << 8; 4], vec![128 << 8; 4]];
        let light = picture_in(&desc, &planes, SDR, Shoulder::default(), true);
        for two in light.as_chunks::<2>().0 {
            let mean = (two[0][0] + two[1][0]) / 2.0;
            assert_eq!(grey(mean, &desc.color, SDR).round(), 180.0);
        }
    }

    /// Every 8-bit grey, and every 10-bit one in legal range in each transfer, comes back from
    /// half floats as it went in.
    #[test]
    fn greys_come_back() {
        let sdr = ColorConfig::default();
        let grey = |y: f64, c: &ColorConfig, s| there_and_back([y, 128.0, 128.0], c, s)[0];
        for v in 0..=255u8 {
            let y = f64::from(v);
            assert!((grey(y, &sdr, SDR) - y).abs() < 0.1, "8-bit {v}");
        }
        for v in 4..=1019u16 {
            let y = f64::from(v) / 4.0;
            let d = (grey(y, &sdr, SDR) - y) * 4.0;
            assert!(d.abs() < 0.4, "10-bit {v}: {d}");
        }
        for t in [Transfer::Pq, Transfer::Hlg] {
            for v in 64..=940u16 {
                let y = f64::from(v) / 4.0;
                let d = (grey(y, &hdr(t), HDR) - y) * 4.0;
                assert!(d.abs() < 0.4, "{t:?} {v}: {d}");
            }
        }
    }

    /// Colours of any three 8-bit codes come back within what the dither leaves alone.
    #[test]
    fn colours_come_back() {
        let mut next = numbers();
        let sdr = ColorConfig::default();
        let full = ColorConfig {
            limited: false,
            matrix: Matrix::Bt601,
            ..sdr
        };
        for _ in 0..50_000 {
            let ycc = [next(), next(), next()].map(|v| f64::from(v & 255));
            for c in [&sdr, &full] {
                let got = there_and_back(ycc, c, SDR);
                for (g, v) in got.iter().zip(ycc) {
                    assert!((g - v).abs() < (1.0 - DITHER) / 2.0, "{ycc:?}: {got:?}");
                }
            }
        }
    }

    /// The change of primaries undoes itself, and white stays white.
    #[test]
    fn primaries_there_and_back() {
        let (a, b) = (Primaries::Bt709, Primaries::Bt2020);
        for l in [[1.0, 1.0, 1.0], [1.0, 0.0, 0.0], [0.2, -0.1, 3.0]] {
            let there = in_primaries(l, a, b);
            let back = in_primaries(there, b, a);
            for (x, y) in back.iter().zip(l) {
                assert!((x - y).abs() < 1e-12, "{l:?}: {back:?}");
            }
        }
        let white = in_primaries([1.0; 3], b, a);
        assert!(white.iter().all(|v| (v - 1.0).abs() < 1e-5), "{white:?}");
        // The tone map's rounded matrix is this one.
        for (r, s) in m2020_709().iter().zip(super::super::transfer::m2020_709()) {
            for (x, y) in r.iter().zip(s) {
                assert!((x - y).abs() < 5e-4);
            }
        }
    }

    /// Whole pictures of any samples come back to the bit, in every layout and size, their
    /// transparent parts black.
    #[test]
    fn pictures_come_back() {
        let mut next = numbers();
        for layout in [
            Fourcc::Shq0,
            Fourcc::Shq2,
            Fourcc::Shq4,
            Fourcc::Shq7,
            Fourcc::Shq9,
        ] {
            for (w, h) in [(16, 8), (7, 5), (1, 1)] {
                let desc = PictureDesc::eight(layout, w, h);
                let mut planes: Vec<Vec<u16>> = desc
                    .plane_sizes()
                    .iter()
                    .map(|&(w, h)| (0..w * h).map(|_| ((next() & 255) as u16) << 8).collect())
                    .collect();
                if let Some(a) = planes.get_mut(3) {
                    a.fill(255 << 8);
                }
                let light = picture_in(&desc, &planes, SDR, Shoulder::default(), false);
                let light: Vec<_> = light.into_iter().map(halves).collect();
                let back = picture_out(&desc, &light, SDR, Shoulder::default());
                assert_eq!(back, planes, "{layout:?} {w}x{h}");
            }
        }
        // Nothing there: black, no colour, no alpha.
        let desc = PictureDesc::eight(Fourcc::Shq7, 2, 1);
        let planes = [vec![200 << 8; 2], vec![90 << 8], vec![30 << 8], vec![0; 2]];
        let light = picture_in(&desc, &planes, SDR, Shoulder::default(), false);
        assert_eq!(light, [[0.0; 4]; 2]);
        let back = picture_out(&desc, &light, SDR, Shoulder::default());
        assert_eq!(
            back,
            [vec![16 << 8; 2], vec![128 << 8], vec![128 << 8], vec![0; 2]]
        );
    }

    /// A white title at half alpha over black is half the light; and beside a pixel that isn't
    /// there, a coloured one keeps its colour, dark on neither side.
    #[test]
    fn titles_have_no_dark_edges() {
        let title = PictureDesc::eight(Fourcc::Shq9, 1, 1);
        let mid = 0.5;
        let p = pixel_in(
            [235.0, 128.0, 128.0],
            mid,
            &title.color,
            SDR,
            Shoulder::default(),
        );
        assert!(p.iter().all(|v| (v - mid).abs() < 1e-12), "{p:?}");
        // Over black the premultiplied colour is the mix.
        assert_eq!(grey(p[0], &title.color, SDR).round(), 180.0);

        // A red pixel and one that isn't there, sharing a chroma sample.
        let desc = PictureDesc::eight(Fourcc::Shq7, 2, 1);
        let red = [63u16 << 8, 102 << 8, 240 << 8];
        let planes = [
            vec![red[0], 16 << 8],
            vec![red[1]],
            vec![red[2]],
            vec![255 << 8, 0],
        ];
        let light = picture_in(&desc, &planes, SDR, Shoulder::default(), false);
        let back = picture_out(&desc, &light, SDR, Shoulder::default());
        assert_eq!(back, planes);

        // Multiplied by alpha on the wire, it is the same light.
        let multiplied = ColorConfig {
            wire_alpha: AlphaMode::Premultiplied,
            ..Default::default()
        };
        let half_signal = [16.0 + 219.0 * mid, 128.0, 128.0];
        let q = pixel_in(half_signal, mid, &multiplied, SDR, Shoulder::default());
        for (a, b) in p.iter().zip(q) {
            assert!((a - b).abs() < 1e-12, "{p:?} {q:?}");
        }
        let (ycc, a) = pixel_out(q, true, &multiplied, SDR, Shoulder::default());
        assert!((ycc[0] - half_signal[0]).abs() < 1e-9 && a == mid);
    }

    /// The dither's 64 values are all different, their mean a half, and a ramp finer than 8 bits
    /// keeps its level on average.
    #[test]
    fn a_ramp_is_dithered_about_its_level() {
        let mut all: Vec<f64> = (0..64).map(|k| threshold(k % 8, k / 8)).collect();
        assert!((all.iter().sum::<f64>() / 64.0 - 0.5).abs() < 1e-12);
        all.sort_by(f64::total_cmp);
        assert!(all.windows(2).all(|w| w[1] > w[0]));
        for step in 0..=1600 {
            let level = 20.0 + f64::from(step) / 16.0;
            let sum: u32 = (0..64)
                .map(|k| u32::from(word(level, Depth::Eight, k % 8, k / 8) >> 8))
                .sum();
            let mean = f64::from(sum) / 64.0;
            assert!((mean - level).abs() < 0.25, "{level}: {mean}");
        }
    }

    /// An HDR picture in an SDR program: the SDR white is white, more is cut off; with a shoulder
    /// there is still a difference above it, rising to its peak.
    #[test]
    fn hdr_is_brought_into_sdr() {
        let pq = hdr(Transfer::Pq);
        let sdr = ColorConfig::default();
        let shown = |nits: f64, shoulder| {
            let signal = super::super::transfer::pq_inverse_eotf(nits);
            let ycc = [16.0 + 219.0 * signal, 128.0, 128.0];
            let p = pixel_in(ycc, 1.0, &pq, SDR, shoulder);
            pixel_out(p, false, &sdr, SDR, shoulder).0[0]
        };
        let cut = Shoulder::default();
        assert_eq!(shown(203.0, cut).round(), 235.0);
        assert_eq!(shown(1000.0, cut).round(), 235.0);
        assert_eq!(shown(101.5, cut).round(), 180.0);
        let bent = Shoulder {
            knee: 0.5,
            ..Default::default()
        };
        assert_eq!(
            shown(101.5, bent).round(),
            180.0,
            "below the knee as it was"
        );
        let mut last = 0.0;
        for nits in (100..=1000).step_by(50) {
            let v = shown(f64::from(nits), bent);
            assert!(v > last, "{nits} nits: {v} after {last}");
            last = v;
        }
        assert_eq!(last.round(), 235.0);
        assert_eq!(shown(4000.0, bent).round(), 235.0);
    }

    /// SDR pictures in an HDR program: their greys are the same in its SDR copy, and in PQ what
    /// the conversion to HDR makes of them. HLG's white in a PQ program is PQ's.
    #[test]
    fn one_mix_for_hdr_and_sdr() {
        let sdr = ColorConfig::default();
        let pq = hdr(Transfer::Pq);
        for y in 16..=235u8 {
            let ycc = [f64::from(y), 128.0, 128.0];
            let p = halves(pixel_in(ycc, 1.0, &sdr, HDR, Shoulder::default()));
            let copy = pixel_out(p, false, &sdr, HDR, Shoulder::default()).0;
            assert!((copy[0] - ycc[0]).abs() < 0.2, "{y}: {copy:?}");
            let main = pixel_out(p, false, &pq, HDR, Shoulder::default()).0;
            let exact = super::super::to_hdr::to_hdr_exact(y, 128, 128, Transfer::Pq, 203.0);
            assert!(
                (main[0] - f64::from(exact[0]) / 256.0).abs() < 0.1,
                "{y}: {main:?} {exact:?}"
            );
        }
        let white = [721.0 / 4.0, 128.0, 128.0];
        let p = pixel_in(white, 1.0, &hdr(Transfer::Hlg), HDR, Shoulder::default());
        let v = pixel_out(p, false, &pq, HDR, Shoulder::default()).0[0] * 4.0;
        assert!((v - 573.0).abs() < 1.0, "{v}");
    }

    /// Whatever the samples, the light is a number a half float has.
    #[test]
    fn light_is_always_a_number() {
        for t in [Transfer::Sdr, Transfer::Pq, Transfer::Hlg] {
            for k in 0..8 {
                let ycc = [0, 1, 2].map(|b| if (k >> b) & 1 == 1 { 255.99 } else { 0.0 });
                let p = pixel_in(ycc, 1.0, &hdr(t), HDR, Shoulder::default());
                assert!(
                    p.iter().all(|v| v.is_finite() && v.abs() <= LIGHT_KEPT),
                    "{t:?} {ycc:?}: {p:?}"
                );
            }
        }
    }

    /// The shader text has the constants in front, each name once.
    #[test]
    fn the_shader_text_is_whole() {
        let text = wgsl();
        for name in [
            "PQ_M1",
            "KR",
            "SDR_GAMMA",
            "DITHER",
            "M2020_709_R2",
            "LUMINANCE",
        ] {
            assert_eq!(
                text.matches(&format!("const {name}: ")).count(),
                1,
                "{name}"
            );
        }
        assert!(text.contains("const PQ_SIGNAL_MOST: f32 = 1.55;"));
    }
}
