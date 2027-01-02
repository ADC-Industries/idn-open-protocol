//! A picture on the application's GPU drawn as NV12, or as P010 for an encoder of 10 bits,
//! into a buffer, scaled to an encoder's size (bilinear, averaged below half size): the step
//! the ways into an encoder that can't be drawn into directly share (NVENC through CUDA,
//! Vulkan Video through FFmpeg's own device, Direct3D 12's textures). P010 lies as NV12
//! does, with two bytes a sample.

use idn_open_protocol::gpu::{Bind, GpuHandIn, GpuPicture, compute_pipeline};
use idn_open_protocol::picture::Depth;
use std::io;

const NV12_WGSL: &str = r#"
struct P { yoff: u32, yrow: u32, sw: u32, sh: u32, cboff: u32, croff: u32, crow: u32, scw: u32, sch: u32, dw: u32, dh: u32, ypitch: u32, uvoff: u32, uvpitch: u32, p1: u32, p2: u32 };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> p: P;

// One word (four bytes) of NV12 each: Y's rows, `ypitch` bytes apart from the buffer's
// start, then CbCr's, `uvpitch` apart from `uvoff`. A row's last word is filled with its
// last sample; nothing is written past it.
@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    var word = 0u;
    if (g.y < p.dh) {
        let x4 = g.x * 4u;
        if (x4 >= p.dw) { return; }
        let fy = (f32(g.y) + 0.5) * f32(p.sh) / f32(p.dh) - 0.5;
        let sx = f32(p.sw) / f32(p.dw);
        let sy = f32(p.sh) / f32(p.dh);
        for (var i = 0u; i < 4u; i = i + 1u) {
            let x = min(x4 + i, p.dw - 1u);
            let fx = (f32(x) + 0.5) * f32(p.sw) / f32(p.dw) - 0.5;
            word = word | (byte(sample(p.yoff, p.yrow, p.sw, p.sh, fx, fy, sx, sy)) << (8u * i));
        }
        dst[(g.y * p.ypitch) / 4u + g.x] = word;
    } else {
        let y = g.y - p.dh;
        let cw = (p.dw + 1u) / 2u;
        let ch = (p.dh + 1u) / 2u;
        let x2 = g.x * 2u;
        if (x2 >= cw || y >= ch) { return; }
        let fy = (f32(y) + 0.5) * f32(p.sch) / f32(ch) - 0.5;
        let sx = f32(p.scw) / f32(cw);
        let sy = f32(p.sch) / f32(ch);
        for (var j = 0u; j < 2u; j = j + 1u) {
            let x = min(x2 + j, cw - 1u);
            let fx = (f32(x) + 0.5) * f32(p.scw) / f32(cw) - 0.5;
            let cb = byte(sample(p.cboff, p.crow, p.scw, p.sch, fx, fy, sx, sy));
            let cr = byte(sample(p.croff, p.crow, p.scw, p.sch, fx, fy, sx, sy));
            word = word | (cb << (16u * j)) | (cr << (16u * j + 8u));
        }
        dst[(p.uvoff + y * p.uvpitch) / 4u + g.x] = word;
    }
}
"#;

/// As [`NV12_WGSL`], P010: one word two luma samples, or one Cb and Cr.
const P010_WGSL: &str = r#"
struct P { yoff: u32, yrow: u32, sw: u32, sh: u32, cboff: u32, croff: u32, crow: u32, scw: u32, sch: u32, dw: u32, dh: u32, ypitch: u32, uvoff: u32, uvpitch: u32, wide: u32, p2: u32 };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> p: P;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    if (g.y < p.dh) {
        let x = g.x * 2u;
        if (x >= p.dw) { return; }
        let next = luma(min(x + 1u, p.dw - 1u), g.y);
        dst[(g.y * p.ypitch) / 4u + g.x] = luma(x, g.y) | (next << 16u);
    } else {
        let y = g.y - p.dh;
        if (g.x >= (p.dw + 1u) / 2u || y >= (p.dh + 1u) / 2u) { return; }
        let cb = chroma(p.cboff, g.x, y);
        let cr = chroma(p.croff, g.x, y);
        dst[(p.uvoff + y * p.uvpitch) / 4u + g.x] = cb | (cr << 16u);
    }
}
"#;

/// A picture drawn as NV12 or P010 (scaled to the encoder's size) into a buffer.
pub(crate) struct Nv12Draw {
    hand: GpuHandIn,
    /// What it draws: NV12 (8 bits), or P010.
    surface: Depth,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
}

/// Where an NV12 or P010 picture's planes lie in a buffer, bytes (each a multiple of 4): Y's
/// rows `ypitch` apart from its start, CbCr's `uvpitch` apart from `uvoff`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Nv12At {
    pub(crate) ypitch: u32,
    pub(crate) uvoff: u32,
    pub(crate) uvpitch: u32,
}

/// `dh` rows of Y, then CbCr's right after them, all `pitch` apart (a buffer of
/// [`nv12_size`]).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn nv12_at(dh: u32, pitch: u32) -> Nv12At {
    Nv12At {
        ypitch: pitch,
        uvoff: pitch * dh,
        uvpitch: pitch,
    }
}

/// The rows' pitch for an NV12 picture `dw` wide, or a P010 one ([`Depth::Sixteen`]):
/// 256-byte aligned.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn nv12_pitch(dw: u32, surface: Depth) -> u32 {
    (dw.div_ceil(4) * 4 * surface.bytes()).next_multiple_of(256)
}

/// An NV12 or P010 buffer's size: Y rows, then half as many CbCr rows.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn nv12_size(dh: u32, pitch: u32) -> u64 {
    u64::from(pitch) * u64::from(dh + dh.div_ceil(2))
}

impl Nv12Draw {
    /// Draws NV12, or P010 for `surface` [`Depth::Sixteen`].
    pub(crate) fn new(hand: &GpuHandIn, surface: Depth) -> Nv12Draw {
        let d = &hand.device;
        let (label, own) = match surface {
            Depth::Eight => ("NV12 for an encoder", NV12_WGSL),
            Depth::Sixteen => ("P010 for an encoder", P010_WGSL),
        };
        let (pipeline, layout) = compute_pipeline(
            d,
            label,
            super::shader(own, surface),
            &[Bind::Read, Bind::Write, Bind::Uniform],
        );
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Nv12Draw {
            hand: hand.clone(),
            surface,
            pipeline,
            layout,
            params,
        }
    }

    /// `pic` drawn into `out` as NV12 (P010) of `dw` × `dh`, its planes where `at` says, the
    /// GPU done with it on return.
    pub(crate) fn draw(
        &self,
        pic: &GpuPicture,
        out: &wgpu::Buffer,
        size: (u32, u32),
        at: Nv12At,
    ) -> io::Result<()> {
        self.draw_then(pic, out, size, at, None)
    }

    /// As [`draw`](Self::draw), with `then` submitted right after it and waited for too.
    pub(crate) fn draw_then(
        &self,
        pic: &GpuPicture,
        out: &wgpu::Buffer,
        (dw, dh): (u32, u32),
        at: Nv12At,
        then: Option<wgpu::CommandBuffer>,
    ) -> io::Result<()> {
        let mut words = super::sample_params(pic, (dw, dh), self.surface)?.to_vec();
        words.extend([at.ypitch, at.uvoff, at.uvpitch, super::wide(pic), 0]);
        let bytes = super::param_bytes(&words);
        self.hand.queue.write_buffer(&self.params, 0, &bytes);
        let group = self
            .hand
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: pic.buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: out.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.params.as_entire_binding(),
                    },
                ],
            });
        let mut enc = self.hand.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &group, &[]);
            // (A word is four samples of a byte, or two of 16 bits.)
            let words = dw.div_ceil(4 / self.surface.bytes());
            pass.dispatch_workgroups(words.div_ceil(64), dh + dh.div_ceil(2), 1);
        }
        let all = std::iter::once(enc.finish()).chain(then);
        let sub = self.hand.queue.submit(all);
        super::wait(&self.hand, sub)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! The GPU's NV12 drawing against the CPU's scaler (`scale::bilinear_planes`,
    //! what CPU pictures are scaled with): the same sample positions (centres, edges
    //! clamped), so the planes agree to within [`MOST`] per sample; the CPU weighs in
    //! 1/256 steps, the GPU in floats.
    use super::*;
    use idn_open_protocol::gpu::{PlaneAt, open_device, slot_layout};
    use std::sync::Arc;

    /// The most a sample may differ from the CPU's.
    const MOST: i32 = 2;
    /// The most the samples may differ on average.
    const MEAN: f64 = 0.5;

    /// A source picture (Y, Cb, Cr of `sizes`) on the GPU, and its planes for the CPU.
    fn source(
        hand: &GpuHandIn,
        sizes: &[(u32, u32); 3],
        seed: &mut u32,
    ) -> (GpuPicture, Vec<Vec<u8>>) {
        let (at, bytes) = slot_layout(sizes, Depth::Eight);
        let mut data = vec![0u8; bytes as usize];
        let mut planes = Vec::new();
        for p in &at {
            let mut samples = Vec::with_capacity((p.width * p.height) as usize);
            for y in 0..p.height as usize {
                for x in 0..p.width as usize {
                    *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let v = ((*seed >> 16) as u8 / 2).wrapping_add((x / 7 + y / 5) as u8);
                    data[p.offset as usize + y * p.row_bytes as usize + x] = v;
                    samples.push(v);
                }
            }
            planes.push(samples);
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        let pic = GpuPicture::eight(Arc::new(buffer), at);
        (pic, planes)
    }

    /// `pic` drawn as NV12 of `dw` × `dh` on the GPU, its planes where `at` says, read
    /// back: Y, then CbCr pairs.
    fn drawn(
        hand: &GpuHandIn,
        draw: &Nv12Draw,
        pic: &GpuPicture,
        (dw, dh): (u32, u32),
        at: Nv12At,
    ) -> Vec<Vec<u8>> {
        let out = Arc::new(hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(at.uvoff) + u64::from(at.uvpitch) * u64::from(dh.div_ceil(2)),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        }));
        draw.draw(pic, &out, (dw, dh), at).unwrap();
        let (cw, ch) = (dw.div_ceil(2), dh.div_ceil(2));
        let plane = |offset, row_bytes, width, height| PlaneAt {
            offset,
            row_bytes,
            width,
            height,
        };
        let planes = vec![
            plane(0, at.ypitch, dw, dh),
            plane(u64::from(at.uvoff), at.uvpitch, 2 * cw, ch),
        ];
        GpuPicture::eight(out, planes).read_planes(hand).unwrap()
    }

    /// The worst and the mean difference of two planes.
    fn differ(a: &[u8], b: &[u8]) -> (i32, f64) {
        assert_eq!(a.len(), b.len());
        let d: Vec<i32> = a
            .iter()
            .zip(b)
            .map(|(x, y)| (*x as i32 - *y as i32).abs())
            .collect();
        let sum: i64 = d.iter().map(|&v| i64::from(v)).sum();
        (
            d.into_iter().max().unwrap_or(0),
            sum as f64 / a.len().max(1) as f64,
        )
    }

    #[test]
    fn nv12_is_drawn_on_the_gpu_as_the_cpu_scales() {
        let Some(hand) = open_device("nv12 test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let draw = Nv12Draw::new(&hand, Depth::Eight);
        let mut seed = 5u32;
        // (source, its chroma: 4:2:0 or 4:2:2, the encoder's size)
        let cases = [
            ((1920u32, 1080u32), false, (1280u32, 720u32)),
            ((1280, 720), true, (1920, 1080)),
            ((1920, 1080), true, (1920, 1080)),
            ((1920, 1080), false, (1920, 1080)),
            ((37, 9), false, (50, 15)),
            // Below half size, averaged: a third, no whole ratio, across only (4:2:2's
            // chroma down too), more samples apart than are taken.
            ((1920, 1080), false, (640, 360)),
            ((1920, 1080), true, (854, 480)),
            ((1920, 1080), false, (426, 240)),
            ((1280, 720), true, (480, 640)),
            ((1920, 1080), false, (96, 54)),
        ];
        for ((sw, sh), four22, (dw, dh)) in cases {
            let sc = (sw.div_ceil(2), if four22 { sh } else { sh.div_ceil(2) });
            let (pic, src) = source(&hand, &[(sw, sh), sc, sc], &mut seed);
            // As the CUDA and Vulkan buffers have the planes, and as Direct3D 12's copies
            // may: CbCr's start aligned past Y, its rows a pitch of their own.
            let pitch = nv12_pitch(dw, Depth::Eight);
            let packed = nv12_at(dh, pitch);
            assert_eq!(
                nv12_size(dh, pitch),
                u64::from(packed.uvoff) + u64::from(pitch) * u64::from(dh.div_ceil(2))
            );
            let apart = Nv12At {
                ypitch: pitch,
                uvoff: (pitch * dh).next_multiple_of(512) + 512,
                uvpitch: pitch + 256,
            };
            let gpu = drawn(&hand, &draw, &pic, (dw, dh), packed);
            assert!(
                gpu == drawn(&hand, &draw, &pic, (dw, dh), apart),
                "{sw}x{sh} to {dw}x{dh}: another place for the planes, other samples"
            );
            let (cw, ch) = (dw.div_ceil(2) as usize, dh.div_ceil(2) as usize);
            let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
            let (scw, sch) = (sc.0 as usize, sc.1 as usize);
            let cpu = idn_open_protocol::scale::bilinear_planes(
                &[
                    (src[0].as_slice(), sw, sh, dw, dh),
                    (src[1].as_slice(), scw, sch, cw, ch),
                    (src[2].as_slice(), scw, sch, cw, ch),
                ],
                (0.0, 0.0, 1.0, 1.0),
            );
            let cbcr: Vec<u8> = cpu[1]
                .iter()
                .zip(&cpu[2])
                .flat_map(|(b, r)| [*b, *r])
                .collect();
            for (what, g, c) in [("Y", &gpu[0], &cpu[0]), ("CbCr", &gpu[1], &cbcr)] {
                let (worst, mean) = differ(g, c);
                let case = format!("{sw}x{sh} (4:2:2 {four22}) to {dw}x{dh}, {what}");
                assert!(worst <= MOST, "{case}: a sample {worst} from the CPU's");
                assert!(mean < MEAN, "{case}: {mean:.3} from the CPU's on average");
            }
        }
    }
}
