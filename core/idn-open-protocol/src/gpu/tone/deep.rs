//! Pictures of 16 bits a sample made into RGB for a screen or for 8-bit planes, keeping what
//! their extra bits say: tone-mapped from all of them where they are HDR, then dithered to 8
//! bits a colour, or handed on in 10 for whoever draws them last to dither.
//!
//! The sums are [`crate::color::linear`]'s, the ones pictures are mixed by: samples to light,
//! BT.2020 to BT.709 primaries, light above the SDR white cut off or bent under it
//! ([`Shoulder`]). The light is then sRGB-encoded, as the 8-bit tone map does it, so that a
//! feed looks the same whichever of the two made its picture. An SDR picture has its matrix
//! undone and nothing else, as the display's own shader does for 8 bits.

use super::*;
use crate::color::linear::{primaries_code, transfer_code};
use crate::shq::Plane16;

/// What a pixel of the result is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Out {
    /// R, G, B, 255: a byte each, dithered. Each chroma sample counts for the pixels it
    /// covers, which halving the chroma again undoes.
    Rgba8,
    /// 10 bits each of R, G and B from the lowest up, and 2 set (`Rgb10a2Unorm`). Chroma is
    /// interpolated between its samples: for looking at.
    Rgb10,
}

/// (After [`crate::color::linear::wgsl`].)
pub(super) const WGSL: &str = r#"
// One invocation: one pixel.
struct Job {
    // Byte offsets of Y, Cb, Cr; the output's row in words.
    offs: vec4<u32>,
    // Row bytes of Y, Cb, Cr; chroma width.
    rows: vec4<u32>,
    // Width, height; pixels to a chroma sample across, down.
    size: vec4<u32>,
    // Chroma height, transfer (0 SDR, 1 PQ, 2 HLG), primaries (2: BT.2020 → BT.709), bytes a
    // sample.
    more: vec4<u32>,
    // 1: 10 bits a colour, chroma interpolated; unused.
    kind: vec4<u32>,
    // Y′ scale (per 8-bit level), black's level, Cr→R, Cb→G.
    ka: vec4<f32>,
    // Cr→G, Cb→B, SDR white (nits), unused.
    kb: vec4<f32>,
    // The shoulder's knee and peak, unused.
    bend: vec4<f32>,
};

@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

// A sample of the plane at byte `at`, in 8-bit levels with their fraction.
fn level(at: u32, row: u32, p: vec2<u32>) -> f32 {
    let i = at + p.y * row + p.x * job.more.w;
    let v = src[i >> 2u] >> ((i & 3u) * 8u);
    if job.more.w == 2u {
        return f32(v & 0xFFFFu) / 256.0;
    }
    return f32(v & 0xFFu);
}

fn chroma(at: u32, row: u32, p: vec2<u32>) -> f32 {
    let last = vec2<u32>(job.rows.w - 1u, job.more.x - 1u);
    if job.kind.x == 0u {
        return level(at, row, min(p / job.size.zw, last));
    }
    let c = (vec2<f32>(p) + vec2<f32>(0.5)) / vec2<f32>(job.size.zw) - vec2<f32>(0.5);
    let f = clamp(c, vec2<f32>(0.0), vec2<f32>(last));
    let a = vec2<u32>(f);
    let b = min(a + vec2<u32>(1u), last);
    let t = f - vec2<f32>(a);
    let top = mix(level(at, row, a), level(at, row, vec2<u32>(b.x, a.y)), t.x);
    let low = mix(level(at, row, vec2<u32>(a.x, b.y)), level(at, row, b), t.x);
    return mix(top, low, t.y);
}

// Light 0–1 → sRGB-encoded.
fn srgb(l: vec3<f32>) -> vec3<f32> {
    let high = 1.055 * signed_pow(l, 1.0 / 2.4) - vec3<f32>(0.055);
    return select(high, 12.92 * l, l <= vec3<f32>(0.0031308));
}

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let p = id.xy;
    if p.x >= job.size.x || p.y >= job.size.y {
        return;
    }
    let y = (level(job.offs.x, job.rows.x, p) - job.ka.y) * job.ka.x;
    let cb = chroma(job.offs.y, job.rows.y, p) - 128.0;
    let cr = chroma(job.offs.z, job.rows.z, p) - 128.0;
    var c = vec3<f32>(
        y + job.ka.z * cr,
        y + job.ka.w * cb + job.kb.x * cr,
        y + job.kb.y * cb,
    );
    if job.more.y != 0u {
        let l = in_primaries(to_light(c, job.more.y, job.kb.z), job.more.z);
        c = srgb(tone_mapped(l, job.bend.x, job.bend.y));
    }
    c = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    let at = p.y * job.offs.w + p.x;
    if job.kind.x == 1u {
        let v = vec3<u32>(round(c * 1023.0));
        dst[at] = v.x | (v.y << 10u) | (v.z << 20u) | 0xC0000000u;
    } else {
        let v = vec3<u32>(floor(c * 255.0 + vec3<f32>(threshold(p.x, p.y))));
        dst[at] = v.x | (v.y << 8u) | (v.z << 16u) | 0xFF000000u;
    }
}
"#;

/// The shader's uniform for `planes` of `depth`: 8 × 16 bytes, as its `Job`.
pub(super) fn job(
    planes: &[PlaneAt],
    depth: Depth,
    (w, h): (u32, u32),
    cfg: &ColorConfig,
    shoulder: Shoulder,
    out: Out,
) -> Vec<u8> {
    let (yp, cbp, crp) = (planes[0], planes[1], planes[2]);
    let (cw, ch) = (cbp.width.max(1), cbp.height.max(1));
    let t = cfg.rgb_terms(1.0);
    let words = [
        yp.offset as u32,
        cbp.offset as u32,
        crp.offset as u32,
        (out_row(w) / 4) as u32,
        yp.row_bytes,
        cbp.row_bytes,
        crp.row_bytes,
        cw,
        w,
        h,
        w.div_ceil(cw),
        h.div_ceil(ch),
        ch,
        transfer_code(cfg.transfer),
        primaries_code(cfg.primaries, Primaries::Bt709),
        depth.bytes(),
        u32::from(out == Out::Rgb10),
        0,
        0,
        0,
    ];
    let floats = [
        t.y as f32,
        t.black as f32,
        t.cr_r as f32,
        t.cb_g as f32,
        t.cr_g as f32,
        t.cb_b as f32,
        cfg.sdr_white_nits.max(1.0),
        0.0,
        shoulder.knee,
        shoulder.peak,
        0.0,
        0.0,
    ];
    let mut u: Vec<u8> = Vec::with_capacity(128);
    for x in words {
        u.extend_from_slice(&x.to_le_bytes());
    }
    for x in floats {
        u.extend_from_slice(&x.to_le_bytes());
    }
    u
}

impl GpuToneMap {
    /// How light above the SDR white is brought under it, from the next picture on. By
    /// default it is cut off there. With a knee below 1 the brightest part of a picture is
    /// bent under white instead, 8-bit pictures' too. (Not on the CPU,
    /// [`crate::color::planes_to_rgba`], which always cuts it off.)
    pub fn set_shoulder(&mut self, shoulder: Shoulder) {
        self.shoulder = shoulder;
    }

    /// `picture` (Y, Cb, Cr of `width` × `height`, as `cfg` describes them, in 16 bits a
    /// sample or 8) as 10-bit RGB for a screen, in a buffer on the same device: HDR
    /// tone-mapped, SDR as it is. The result is one plane laid out as
    /// [`tone_map`](Self::tone_map)'s, 4 bytes a pixel, but each pixel one word as an
    /// `Rgb10a2Unorm` texture has it: copy it into one, and dither as you draw to 8 bits
    /// ([`crate::color::linear::threshold`]). The same errors as `tone_map`.
    pub fn rgb10(
        &mut self,
        hand: &GpuHandIn,
        picture: &GpuPicture,
        width: u32,
        height: u32,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        self.run_deep(hand, picture, (width, height), cfg, Out::Rgb10)
    }

    /// [`rgb10`](Self::rgb10) of a picture whose 16-bit planes are in this program's memory
    /// ([`crate::shq::Picture::precise`]), put on the GPU as
    /// [`tone_map_planes`](Self::tone_map_planes) puts 8-bit ones.
    pub fn rgb10_planes(
        &mut self,
        hand: &GpuHandIn,
        planes: &[Plane16],
        width: u32,
        height: u32,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        let here: Vec<Here<'_>> = planes
            .iter()
            .map(|p| Here {
                width: p.width,
                height: p.height,
                // (Little-endian on the GPU, as every machine this runs on is.)
                data: bytemuck::cast_slice(&p.data),
            })
            .collect();
        let picture = self.put_up(hand, &here, Depth::Sixteen, (width, height))?;
        self.rgb10(hand, &picture, width, height, cfg)
    }

    /// `picture` through the shader here, which is made at the first one.
    pub(super) fn run_deep(
        &mut self,
        hand: &GpuHandIn,
        picture: &GpuPicture,
        (width, height): (u32, u32),
        cfg: &ColorConfig,
        out: Out,
    ) -> io::Result<GpuPicture> {
        let end = extent(picture, width, height)?;
        if self.deep.is_none() {
            let d = &hand.device;
            let source = crate::color::linear::wgsl() + WGSL;
            let made = caught(d, || {
                compute_pipelines(d, "deep pictures", source, &self.layout, ["main"])
            });
            let [pipeline] = made.map_err(io::Error::other)?;
            self.deep = Some(pipeline);
        }
        let u = job(
            &picture.planes,
            picture.desc.depth,
            (width, height),
            cfg,
            self.shoulder,
            out,
        );
        self.run(
            hand,
            true,
            (picture.buffer.as_ref(), end),
            (width, height),
            &u,
        )
    }
}

#[cfg(test)]
mod tests;
