//! HDR pictures (PQ, HLG) tone-mapped to SDR RGBA on the GPU: what
//! [`crate::color::planes_to_rgba`] does on the CPU for an HDR [`ColorConfig`], done to a
//! picture already on the GPU ([`GpuPicture`], 8-bit planes), into an RGBA buffer there. A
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
//! CPU tone map uploads (4:2:2), and none of its work. 8 bits are what such a picture has
//! here: decoders hand the receiver 8-bit planes, which the CPU's tone map reads too.

use super::*;
use crate::color::{ColorConfig, Primaries, Transfer};
use crate::shq::Plane;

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

// (PQ_*, HLG_*, KR, KB come first, from idn_open_protocol::color::transfer::wgsl(): the
// CPU's constants.)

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
    // ST 2084 EOTF: nits, over the SDR white, capped at 8.0 as the CPU's table is.
    let p = pw(s, 1.0 / PQ_M2);
    let nits = pw(max(p - PQ_C1, 0.0) / (PQ_C2 - PQ_C3 * p), 1.0 / PQ_M1) * 10000.0;
    return min(nits / job.kb.z, 8.0);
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
        let gain = 1000.0 * pw(ys, 0.2) / job.kb.z;
        l = min(l * gain, vec3<f32>(8.0));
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
    out: Buffers,
    /// Planes from this program's memory: written into `staging` (kept mapped), copied
    /// into one of `up` on the GPU.
    up: Buffers,
    staging: Staging,
}

/// Planes from memory packed one after another in a buffer (rows `width` bytes, each
/// plane on 4 bytes): where each lies, and the bytes they take (a multiple of 4).
fn packed_layout(planes: &[Plane]) -> (Vec<PlaneAt>, u64) {
    let mut at = 0u64;
    let placed = planes
        .iter()
        .map(|p| {
            let a = PlaneAt {
                offset: at,
                row_bytes: p.width as u32,
                width: p.width as u32,
                height: p.height as u32,
            };
            at = (at + (p.width * p.height) as u64).next_multiple_of(4);
            a
        })
        .collect();
    (placed, at.max(4))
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
    let (kr, kb) = cfg.matrix.kr_kb();
    let kg = 1.0 - kr - kb;
    let (ys, cs, yo) = if cfg.limited {
        (1.0 / 219.0, 1.0 / 224.0, 16.0)
    } else {
        (1.0 / 255.0, 1.0 / 255.0, 0.0)
    };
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
    let m = crate::color::BT2020_TO_709.map(|r| r.map(|v| v as f64 / 2048.0));
    let floats = [
        ys,
        yo,
        2.0 * (1.0 - kr) * cs,
        -2.0 * (1.0 - kb) * kb / kg * cs,
        -2.0 * (1.0 - kr) * kr / kg * cs,
        2.0 * (1.0 - kb) * cs,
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
        let validation = hand.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let internal = hand.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let t = Self::make(&hand.device);
        let errors = [block_on(internal.pop()), block_on(validation.pop())];
        match errors.into_iter().flatten().next() {
            Some(err) => Err(err.to_string()),
            None => Ok(t),
        }
    }

    fn make(device: &wgpu::Device) -> GpuToneMap {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("HDR tone map"),
            source: wgpu::ShaderSource::Wgsl((crate::color::transfer::wgsl() + TONE_WGSL).into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("HDR tone map"),
            entries: &[
                entry(0, wgpu::BufferBindingType::Uniform),
                entry(1, wgpu::BufferBindingType::Storage { read_only: true }),
                entry(2, wgpu::BufferBindingType::Storage { read_only: false }),
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("HDR tone map"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("HDR tone map"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        GpuToneMap {
            pipeline,
            layout,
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
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("tone map: {m}"));
        if cfg.transfer == Transfer::Sdr {
            return Err(bad("not an HDR picture"));
        }
        if planes.len() < 3 || width == 0 || height == 0 {
            return Err(bad("no picture"));
        }
        let planes = &planes[..3];
        let short = |p: &Plane| {
            p.data.len() < p.width * p.height
                || p.width > u32::MAX as usize
                || p.height > u32::MAX as usize
        };
        if planes.iter().any(short) {
            return Err(bad("a plane shorter than its size"));
        }
        let (at, bytes) = packed_layout(planes);
        if !planes_of(&at, width, height) {
            return Err(bad("planes not of the picture's size"));
        }
        // (Checked before going up: a picture too large goes nowhere.)
        let out = (width as u64 * 4).next_multiple_of(ROW_ALIGN) * height as u64;
        room(hand, bytes, out, width, height)?;
        let buffer = self.up.get(&hand.device, bytes);
        let wrote = self.staging.upload(
            hand,
            bytes,
            |view| {
                for (p, a) in planes.iter().zip(&at) {
                    let (o, n) = (a.offset as usize, p.width * p.height);
                    view.slice(o..o + n).copy_from_slice(&p.data[..n]);
                }
                true
            },
            |enc, up| enc.copy_buffer_to_buffer(up, 0, &buffer, 0, bytes),
        )?;
        if !wrote {
            return Err(io::Error::other("tone map: the planes didn't go up"));
        }
        self.tone_map(hand, &GpuPicture { buffer, planes: at }, width, height, cfg)
    }

    /// `picture` (Y, Cb, Cr of `width` × `height`, as `cfg` describes them, its transfer PQ
    /// or HLG) tone-mapped into a buffer of RGBA on the same device, submitted (what is
    /// submitted after it on the queue sees it). The result has one plane: `width * 4`
    /// bytes a row, rows on [`ROW_ALIGN`] (what a copy into a texture needs). An error of
    /// kind `FileTooLarge`: this picture is more than the device's buffers take (the next
    /// may fit); `InvalidInput`: not an HDR picture its planes describe; any other: the
    /// GPU couldn't do it.
    pub fn tone_map(
        &mut self,
        hand: &GpuHandIn,
        picture: &GpuPicture,
        width: u32,
        height: u32,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("tone map: {m}"));
        if cfg.transfer == Transfer::Sdr {
            return Err(bad("not an HDR picture"));
        }
        let p = &picture.planes;
        if p.len() < 3 || width == 0 || height == 0 {
            return Err(bad("no picture"));
        }
        if !planes_of(p, width, height) {
            return Err(bad("planes not of the picture's size"));
        }
        // The planes' extent: what the shader reads, bound (a slot may be larger).
        let end = p[..3]
            .iter()
            .map(|q| q.offset + q.row_bytes as u64 * q.height as u64)
            .max()
            .unwrap_or(0)
            .next_multiple_of(4);
        if p[..3]
            .iter()
            .any(|q| q.row_bytes < q.width || q.offset > u32::MAX as u64)
            || end > picture.buffer.size()
        {
            return Err(bad("a plane outside its buffer"));
        }
        let out_row = (width as u64 * 4).next_multiple_of(ROW_ALIGN);
        let out_size = out_row * height as u64;
        room(hand, end, out_size, width, height)?;
        let d = &hand.device;
        let out = self.out.get(d, out_size);
        let u = job_bytes(p, (width, height), out_row as u32, cfg);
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
            .copy_from_slice(&u);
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
                        buffer: &picture.buffer,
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
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(width.div_ceil(64), height, 1);
        }
        hand.queue.submit([enc.finish()]);
        Ok(GpuPicture {
            buffer: out,
            planes: vec![PlaneAt {
                offset: 0,
                row_bytes: out_row as u32,
                width: width * 4,
                height,
            }],
        })
    }
}

#[cfg(test)]
mod tests;
