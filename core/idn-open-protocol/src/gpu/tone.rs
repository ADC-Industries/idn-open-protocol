//! HDR pictures (PQ, HLG) tone-mapped to SDR RGBA on the GPU: what
//! [`crate::color::planes_to_rgba`] does on the CPU for an HDR [`ColorConfig`], done to a
//! picture already on the GPU ([`GpuPicture`]), into an RGBA buffer there. A
//! display then copies it into its texture: no reading back, no RGBA upload (at 2160p a
//! picture read back, tone-mapped and its 33 MB uploaded again each frame).
//!
//! The arithmetic is the CPU's (`color.rs`, `planes_to_rgba_hdr`) in `f32` where the CPU
//! looks values up in fixed-point tables: Y′CbCr → R′G′B′ with the configured matrix and
//! range, chroma the nearest sample as the CPU takes it, R′G′B′ clamped to 0–1, the PQ
//! EOTF (nits over `sdr_white_nits`, capped at 8.0) or HLG's inverse OETF and its OOTF
//! for a 1000 nit display (γ 1.2, on the BT.2020 luminance), BT.2020 → BT.709 primaries
//! with the CPU's own matrix, clipped, sRGB-encoded. Opaque output (alpha 255): what the
//! display draws. The constants come from [`crate::color::transfer::wgsl`].
//!
//! A picture decoded on the CPU (a codec's, SpeedHQ's where the GPU can't) goes up as its
//! 8-bit planes ([`GpuToneMap::tone_map_planes`]): about half the bytes of the RGBA a
//! CPU tone map uploads (4:2:2), and none of its work.
//!
//! **Pictures of 16 bits a sample** have a shader of their own ([`deep`]), with the sums
//! pictures are mixed by ([`crate::color::linear`]): dithered into the same RGBA, or made
//! into 10 bits a colour for a screen, SDR ones too ([`GpuToneMap::rgb10`]). An 8-bit
//! picture goes through the shader here and comes out as it always did.

use super::*;
use crate::color::linear::Shoulder;
use crate::color::{ColorConfig, Primaries, Transfer};
use crate::shq::{Fourcc, Plane};

mod deep;

const TONE_WGSL: &str = r#"
// One invocation: one pixel. Planes of 8-bit samples, four to a word.
struct Job {
    // Byte offsets of Y, Cb, Cr; the output's row in words.
    offs: vec4<u32>,
    // Row bytes of Y, Cb, Cr; chroma width.
    rows: vec4<u32>,
    // Width, height; pixels to a chroma sample across, down.
    size: vec4<u32>,
    // Chroma height, transfer (0 PQ, 1 HLG), BT.2020 → BT.709 (1), unused.
    more: vec4<u32>,
    // Y′ scale (per level), Y′ offset (levels), Cr→R, Cb→G.
    ka: vec4<f32>,
    // Cr→G, Cb→B, SDR white (nits), unused.
    kb: vec4<f32>,
    // BT.2020 → BT.709 rows (linear light).
    m0: vec4<f32>,
    m1: vec4<f32>,
    m2: vec4<f32>,
};

@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

fn rd(i: u32) -> f32 {
    return f32((src[i >> 2u] >> ((i & 3u) * 8u)) & 0xFFu);
}

// (PQ_*, HLG_*, LIGHT_MOST, KR, KB come first, from
// idn_open_protocol::color::transfer::wgsl(): the CPU's constants.)

// x^y for x ≥ 0 (0 for 0: pow's own result there is undefined).
fn pw(x: f32, y: f32) -> f32 {
    return select(0.0, pow(x, y), x > 0.0);
}

// R′ (0–1) → linear light, 1.0 the SDR white.
fn linear(v: f32) -> f32 {
    let s = clamp(v, 0.0, 1.0);
    if job.more.y == 1u {
        // HLG inverse OETF: scene light 0–1 (the OOTF follows on the pixel).
        if s <= 0.5 {
            return s * s / 3.0;
        }
        return (exp((s - HLG_C) / HLG_A) + HLG_B) / 12.0;
    }
    // ST 2084 EOTF: nits, over the SDR white, capped as the CPU's table is.
    let p = pw(s, 1.0 / PQ_M2);
    let nits = pw(max(p - PQ_C1, 0.0) / (PQ_C2 - PQ_C3 * p), 1.0 / PQ_M1) * 10000.0;
    return min(nits / job.kb.z, LIGHT_MOST);
}

// Linear 0–1 → sRGB-encoded 8 bits, clipped.
fn srgb(l: f32) -> u32 {
    let c = clamp(l, 0.0, 1.0);
    let v = select(1.055 * pw(c, 1.0 / 2.4) - 0.055, 12.92 * c, c <= 0.0031308);
    return u32(clamp(round(v * 255.0), 0.0, 255.0));
}

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= job.size.x || y >= job.size.y {
        return;
    }
    let cx = min(x / job.size.z, job.rows.w - 1u);
    let cy = min(y / job.size.w, job.more.x - 1u);
    let yv = (rd(job.offs.x + y * job.rows.x + x) - job.ka.y) * job.ka.x;
    let cb = rd(job.offs.y + cy * job.rows.y + cx) - 128.0;
    let cr = rd(job.offs.z + cy * job.rows.z + cx) - 128.0;
    var l = vec3<f32>(
        linear(yv + job.ka.z * cr),
        linear(yv + job.ka.w * cb + job.kb.x * cr),
        linear(yv + job.kb.y * cb),
    );
    if job.more.y == 1u {
        // Scene → display: L_w · Y_s^(γ−1) over the SDR white, Y_s on BT.2020's weights.
        let ys = clamp(KR * l.x + (1.0 - KR - KB) * l.y + KB * l.z, 0.0, 1.0);
        let gain = HLG_PEAK * pw(ys, HLG_OOTF_POWER) / job.kb.z;
        l = min(l * gain, vec3<f32>(LIGHT_MOST));
    }
    if job.more.z == 1u {
        l = vec3<f32>(dot(job.m0.xyz, l), dot(job.m1.xyz, l), dot(job.m2.xyz, l));
    }
    dst[y * job.offs.w + x] = srgb(l.x) | (srgb(l.y) << 8u) | (srgb(l.z) << 16u) | 0xFF000000u;
}
"#;

/// HDR pictures on the GPU tone-mapped to SDR RGBA there (the module's description): its
/// pipeline on one device and the RGBA buffers it hands out.
pub struct GpuToneMap {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    /// [`deep`]'s, on the same layout, made at the first picture that needs it.
    deep: Option<wgpu::ComputePipeline>,
    /// How light above the SDR white is brought under it.
    shoulder: Shoulder,
    out: Buffers,
    /// Planes from this program's memory: written into `staging` (kept mapped), copied
    /// into one of `up` on the GPU.
    up: Buffers,
    staging: Staging,
}

/// A plane in this program's memory: its size in samples, and their bytes.
struct Here<'a> {
    width: usize,
    height: usize,
    data: &'a [u8],
}

/// Planes from memory of `sample` bytes a sample packed one after another in a buffer (rows
/// with nothing between them, each plane on 4 bytes): where each lies, and the bytes they
/// take (a multiple of 4).
fn packed_layout(planes: &[Here<'_>], sample: usize) -> (Vec<PlaneAt>, u64) {
    let mut at = 0u64;
    let placed = planes
        .iter()
        .map(|p| {
            let a = PlaneAt {
                offset: at,
                row_bytes: (p.width * sample) as u32,
                width: p.width as u32,
                height: p.height as u32,
            };
            at = (at + (p.width * p.height * sample) as u64).next_multiple_of(4);
            a
        })
        .collect();
    (placed, at.max(4))
}

/// A picture that isn't one to be tone-mapped, and why.
fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("tone map: {m}"))
}

/// The bytes a row of a result `width` pixels wide takes: 4 a pixel, on [`ROW_ALIGN`].
fn out_row(width: u32) -> u64 {
    (width as u64 * 4).next_multiple_of(ROW_ALIGN)
}

/// Where the first three planes of `picture` end in its buffer (a slot may be larger): what
/// a shader reads, a multiple of 4. `InvalidInput`: they aren't those of a `width` ×
/// `height` picture, or not inside it.
fn extent(picture: &GpuPicture, width: u32, height: u32) -> io::Result<u64> {
    let p = &picture.planes;
    if p.len() < 3 || width == 0 || height == 0 {
        return Err(bad("no picture"));
    }
    if !planes_of(p, width, height) {
        return Err(bad("planes not of the picture's size"));
    }
    let end = p[..3]
        .iter()
        .map(|q| q.offset + q.row_bytes as u64 * q.height as u64)
        .max()
        .unwrap_or(0)
        .next_multiple_of(4);
    let sample = picture.desc.depth.bytes();
    if p[..3].iter().any(|q| {
        u64::from(q.row_bytes) < u64::from(q.width) * u64::from(sample)
            || q.offset > u32::MAX as u64
            || !q.offset.is_multiple_of(u64::from(sample))
            || !q.row_bytes.is_multiple_of(sample)
    }) || end > picture.buffer.size()
    {
        return Err(bad("a plane outside its buffer"));
    }
    Ok(end)
}

/// What `make` makes on `device`, or the error the device had for it, caught here: its other
/// users go on.
fn caught<T>(device: &wgpu::Device, make: impl FnOnce() -> T) -> Result<T, String> {
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let made = make();
    let errors = [block_on(internal.pop()), block_on(validation.pop())];
    match errors.into_iter().flatten().next() {
        Some(err) => Err(err.to_string()),
        None => Ok(made),
    }
}

/// Whether `p` (Y, Cb, Cr: at least three) are the planes of a `width` × `height`
/// picture: Y at least its size, chroma alike, not empty and no larger.
fn planes_of(p: &[PlaneAt], width: u32, height: u32) -> bool {
    let (yp, cbp, crp) = (p[0], p[1], p[2]);
    yp.width >= width
        && yp.height >= height
        && cbp.width > 0
        && cbp.height > 0
        && (crp.width, crp.height) == (cbp.width, cbp.height)
        && cbp.width <= width
        && cbp.height <= height
}

/// Whether planes taking `input` bytes and an RGBA result of `output` bytes fit the
/// device's buffers; `FileTooLarge` (this picture, `width` × `height`, the CPU's) if not.
fn room(hand: &GpuHandIn, input: u64, output: u64, width: u32, height: u32) -> io::Result<()> {
    let lim = hand.device.limits();
    let most = lim.max_storage_buffer_binding_size.min(lim.max_buffer_size);
    if input > most || output > most {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "tone map: {width}×{height} is more than the GPU's buffers take ({} MB)",
                most >> 20
            ),
        ));
    }
    Ok(())
}

/// The tone mapper's uniform for `cfg`: 9 × 16 bytes, as `Job` in the shader.
fn job_bytes(planes: &[PlaneAt], (w, h): (u32, u32), out_row: u32, cfg: &ColorConfig) -> Vec<u8> {
    let (yp, cbp, crp) = (planes[0], planes[1], planes[2]);
    let (cw, ch) = (cbp.width.max(1), cbp.height.max(1));
    let (sx, sy) = (w.div_ceil(cw), h.div_ceil(ch));
    // The CPU's terms (`planes_to_rgba_hdr`): R′G′B′ 0–1 from 8-bit levels.
    let t = cfg.rgb_terms(1.0);
    let mut u: Vec<u8> = Vec::with_capacity(144);
    let words = [
        yp.offset as u32,
        cbp.offset as u32,
        crp.offset as u32,
        out_row / 4,
        yp.row_bytes,
        cbp.row_bytes,
        crp.row_bytes,
        cw,
        w,
        h,
        sx,
        sy,
        ch,
        u32::from(cfg.transfer == Transfer::Hlg),
        u32::from(cfg.primaries == Primaries::Bt2020),
        0,
    ];
    for x in words {
        u.extend_from_slice(&x.to_le_bytes());
    }
    let m = crate::color::transfer::m2020_709();
    let floats = [
        t.y,
        t.black,
        t.cr_r,
        t.cb_g,
        t.cr_g,
        t.cb_b,
        cfg.sdr_white_nits.max(1.0) as f64,
        0.0,
        m[0][0],
        m[0][1],
        m[0][2],
        0.0,
        m[1][0],
        m[1][1],
        m[1][2],
        0.0,
        m[2][0],
        m[2][1],
        m[2][2],
        0.0,
    ];
    for x in floats {
        u.extend_from_slice(&(x as f32).to_le_bytes());
    }
    u
}

impl GpuToneMap {
    /// Its pipeline on `hand`'s device, or why the device can't run it: its errors caught
    /// here (as the SpeedHQ encoder's), so the device's other users go on and pictures are
    /// tone-mapped on the CPU.
    pub fn new(hand: &GpuHandIn) -> Result<GpuToneMap, String> {
        caught(&hand.device, || Self::make(&hand.device))
    }

    fn make(device: &wgpu::Device) -> GpuToneMap {
        let (pipeline, layout) = compute_pipeline(
            device,
            "HDR tone map",
            crate::color::transfer::wgsl() + TONE_WGSL,
            &[Bind::Uniform, Bind::Read, Bind::Write],
        );
        GpuToneMap {
            pipeline,
            layout,
            deep: None,
            shoulder: Shoulder::default(),
            out: Buffers::new(
                "HDR tone-mapped",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                3,
            ),
            up: Buffers::new(
                "HDR planes up",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                2,
            ),
            staging: Staging::new("HDR planes up"),
        }
    }

    /// `planes` (8-bit Y, Cb, Cr of `width` × `height` in this program's memory, as
    /// [`crate::color::planes_to_rgba`] takes them: a picture decoded on the CPU) put on
    /// the GPU and tone-mapped there as [`tone_map`](Self::tone_map) does, into the same
    /// kind of RGBA buffer. They go up packed through a staging buffer kept mapped; the
    /// copy and the tone map run in turn on the queue (nothing is waited for here). The
    /// same errors as [`tone_map`](Self::tone_map) (`InvalidInput` also for a plane
    /// shorter than its size says), and any other: the GPU couldn't do it.
    pub fn tone_map_planes(
        &mut self,
        hand: &GpuHandIn,
        planes: &[Plane],
        width: u32,
        height: u32,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        if cfg.transfer == Transfer::Sdr {
            return Err(bad("not an HDR picture"));
        }
        let here: Vec<Here<'_>> = planes
            .iter()
            .map(|p| Here {
                width: p.width,
                height: p.height,
                data: &p.data,
            })
            .collect();
        let picture = self.put_up(hand, &here, Depth::Eight, (width, height))?;
        self.tone_map(hand, &picture, width, height, cfg)
    }

    /// The first three of `planes` (samples of `depth`) of a `width` × `height` picture put
    /// on the GPU, packed, through the staging buffer.
    fn put_up(
        &mut self,
        hand: &GpuHandIn,
        planes: &[Here<'_>],
        depth: Depth,
        (width, height): (u32, u32),
    ) -> io::Result<GpuPicture> {
        if planes.len() < 3 || width == 0 || height == 0 {
            return Err(bad("no picture"));
        }
        let planes = &planes[..3];
        let sample = depth.bytes() as usize;
        let short = |p: &Here<'_>| {
            p.data.len() < p.width * p.height * sample
                || p.width > u32::MAX as usize
                || p.height > u32::MAX as usize
        };
        if planes.iter().any(short) {
            return Err(bad("a plane shorter than its size"));
        }
        let (at, bytes) = packed_layout(planes, sample);
        if !planes_of(&at, width, height) {
            return Err(bad("planes not of the picture's size"));
        }
        // (Checked before going up: a picture too large goes nowhere.)
        room(hand, bytes, out_row(width) * height as u64, width, height)?;
        let buffer = self.up.get(&hand.device, bytes);
        let wrote = self.staging.upload(
            hand,
            bytes,
            |view| {
                for (p, a) in planes.iter().zip(&at) {
                    let (o, n) = (a.offset as usize, p.width * p.height * sample);
                    view.slice(o..o + n).copy_from_slice(&p.data[..n]);
                }
                true
            },
            |enc, up| enc.copy_buffer_to_buffer(up, 0, &buffer, 0, bytes),
        )?;
        if !wrote {
            return Err(io::Error::other("tone map: the planes didn't go up"));
        }
        let mut picture = GpuPicture::eight(buffer, at);
        if depth == Depth::Sixteen {
            picture.desc.depth = depth;
            picture.desc.bits = 16;
        }
        Ok(picture)
    }

    /// `picture` (Y, Cb, Cr of `width` × `height`, as `cfg` describes them, its transfer PQ
    /// or HLG) tone-mapped into a buffer of RGBA on the same device, submitted (what is
    /// submitted after it on the queue sees it). The result has one plane: `width * 4`
    /// bytes a row, rows on [`ROW_ALIGN`] (what a copy into a texture needs). An error of
    /// kind `FileTooLarge`: this picture is more than the device's buffers take (the next
    /// may fit); `InvalidInput`: not an HDR picture its planes describe; any other: the GPU
    /// couldn't do it. One of 16-bit samples, or any with a
    /// [`shoulder`](Self::set_shoulder), comes out dithered.
    pub fn tone_map(
        &mut self,
        hand: &GpuHandIn,
        picture: &GpuPicture,
        width: u32,
        height: u32,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        if cfg.transfer == Transfer::Sdr {
            return Err(bad("not an HDR picture"));
        }
        if picture.desc.depth == Depth::Sixteen || self.shoulder.knee < 1.0 {
            return self.run_deep(hand, picture, (width, height), cfg, deep::Out::Rgba8);
        }
        let end = extent(picture, width, height)?;
        let row = out_row(width) as u32;
        let u = job_bytes(&picture.planes, (width, height), row, cfg);
        self.run(
            hand,
            false,
            (picture.buffer.as_ref(), end),
            (width, height),
            &u,
        )
    }

    /// The shader here, or [`deep`]'s (made before), given the first `end` bytes of `src` and
    /// its uniform `u`, submitted: a `width` × `height` picture of 4 bytes a pixel.
    fn run(
        &mut self,
        hand: &GpuHandIn,
        deep: bool,
        (src, end): (&wgpu::Buffer, u64),
        (width, height): (u32, u32),
        u: &[u8],
    ) -> io::Result<GpuPicture> {
        let out_row = out_row(width);
        let out_size = out_row * height as u64;
        room(hand, end, out_size, width, height)?;
        let d = &hand.device;
        let out = self.out.get(d, out_size);
        let pipeline = match &self.deep {
            Some(p) if deep => p,
            _ => &self.pipeline,
        };
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("HDR tone map"),
            size: u.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: true,
        });
        params
            .slice(..)
            .get_mapped_range_mut()
            .map_err(|e| io::Error::other(format!("tone map: {e}")))?
            .copy_from_slice(u);
        params.unmap();
        let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("HDR tone map"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: src,
                        offset: 0,
                        size: std::num::NonZeroU64::new(end),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: out.as_entire_binding(),
                },
            ],
        });
        let mut enc = d.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(width.div_ceil(64), height, 1);
        }
        hand.queue.submit([enc.finish()]);
        let rgba = PlaneAt {
            offset: 0,
            row_bytes: out_row as u32,
            width: width * 4,
            height,
        };
        // (Its layout and matrix say nothing: it is R, G, B, A.)
        let desc = PictureDesc::eight(Fourcc::Shq4, width, height);
        Ok(GpuPicture::new(out, vec![rgba], desc))
    }
}

#[cfg(test)]
mod tests;
