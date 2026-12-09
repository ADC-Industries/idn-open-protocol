//! A picture on the application's GPU drawn as NV12 into a buffer, scaled to an
//! encoder's size (bilinear): the step both ways into an encoder that can't be drawn into
//! directly share (NVENC through CUDA, Vulkan Video through FFmpeg's own device).

use crate::gpu_convert::err;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use std::io;

const NV12_WGSL: &str = r#"
struct P { yoff: u32, yrow: u32, sw: u32, sh: u32, cboff: u32, croff: u32, crow: u32, scw: u32, sch: u32, dw: u32, dh: u32, pitch: u32 };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> p: P;

fn at(off: u32, row: u32, x: u32, y: u32) -> f32 {
    let i = off + y * row + x;
    return f32((src[i >> 2u] >> ((i & 3u) * 8u)) & 255u);
}
fn sample(off: u32, row: u32, w: u32, h: u32, fx: f32, fy: f32) -> f32 {
    let x = clamp(fx, 0.0, f32(w - 1u));
    let y = clamp(fy, 0.0, f32(h - 1u));
    let x0 = u32(floor(x));
    let y0 = u32(floor(y));
    let x1 = min(x0 + 1u, w - 1u);
    let y1 = min(y0 + 1u, h - 1u);
    let ax = x - f32(x0);
    let ay = y - f32(y0);
    return mix(mix(at(off, row, x0, y0), at(off, row, x1, y0), ax), mix(at(off, row, x0, y1), at(off, row, x1, y1), ax), ay);
}
fn byte(v: f32) -> u32 { return u32(round(clamp(v, 0.0, 255.0))); }

// One word (four bytes) of NV12 each: Y rows `pitch` apart, then the CbCr rows.
@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let words = p.pitch / 4u;
    if (g.x >= words) { return; }
    let ch = (p.dh + 1u) / 2u;
    var w = 0u;
    if (g.y < p.dh) {
        let fy = (f32(g.y) + 0.5) * f32(p.sh) / f32(p.dh) - 0.5;
        for (var i = 0u; i < 4u; i = i + 1u) {
            let x = g.x * 4u + i;
            if (x < p.dw) {
                let fx = (f32(x) + 0.5) * f32(p.sw) / f32(p.dw) - 0.5;
                w = w | (byte(sample(p.yoff, p.yrow, p.sw, p.sh, fx, fy)) << (8u * i));
            }
        }
        dst[g.y * words + g.x] = w;
    } else if (g.y < p.dh + ch) {
        let y = g.y - p.dh;
        let cw = (p.dw + 1u) / 2u;
        let fy = (f32(y) + 0.5) * f32(p.sch) / f32(ch) - 0.5;
        for (var j = 0u; j < 2u; j = j + 1u) {
            let cx = g.x * 2u + j;
            if (cx < cw) {
                let fx = (f32(cx) + 0.5) * f32(p.scw) / f32(cw) - 0.5;
                w = w | (byte(sample(p.cboff, p.crow, p.scw, p.sch, fx, fy)) << (16u * j));
                w = w | (byte(sample(p.croff, p.crow, p.scw, p.sch, fx, fy)) << (16u * j + 8u));
            }
        }
        dst[g.y * words + g.x] = w;
    }
}
"#;

/// A picture drawn as NV12 (scaled to the encoder's size) into a buffer: the step both
/// ways into an encoder that can't be drawn into (NVENC through CUDA, Vulkan Video
/// through FFmpeg's own device) share.
pub(crate) struct Nv12Draw {
    hand: GpuHandIn,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
}

/// The rows' pitch for an NV12 picture `dw` wide: 256-byte aligned.
pub(crate) fn nv12_pitch(dw: u32) -> u32 {
    (dw.div_ceil(4) * 4).next_multiple_of(256)
}

/// An NV12 buffer's size: Y rows, then half as many CbCr rows.
pub(crate) fn nv12_size(dh: u32, pitch: u32) -> u64 {
    u64::from(pitch) * u64::from(dh + dh.div_ceil(2))
}

impl Nv12Draw {
    pub(crate) fn new(hand: &GpuHandIn) -> Nv12Draw {
        let d = &hand.device;
        let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("into NVENC"),
            source: wgpu::ShaderSource::Wgsl(NV12_WGSL.into()),
        });
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty,
            count: None,
        };
        let storage = |read_only| wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        };
        let layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("into NVENC"),
            entries: &[
                entry(0, storage(true)),
                entry(1, storage(false)),
                entry(
                    2,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
            ],
        });
        let pl = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("into NVENC"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("into NVENC"),
            layout: Some(&pl),
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("into NVENC"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Nv12Draw {
            hand: hand.clone(),
            pipeline,
            layout,
            params,
        }
    }

    /// `pic` drawn into `out` as NV12 of `dw` × `dh`, rows `pitch` apart, the GPU done
    /// with it on return.
    pub(crate) fn draw(
        &self,
        pic: &GpuPicture,
        out: &wgpu::Buffer,
        (dw, dh): (u32, u32),
        pitch: u32,
    ) -> io::Result<()> {
        let [y, cb, cr] = &pic.planes[..] else {
            return Err(err("a picture without three planes"));
        };
        let words = [
            y.offset as u32,
            y.row_bytes,
            y.width,
            y.height,
            cb.offset as u32,
            cr.offset as u32,
            cb.row_bytes,
            cb.width,
            cb.height,
            dw,
            dh,
            pitch,
        ];
        let bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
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
            pass.dispatch_workgroups((pitch / 4).div_ceil(64), dh + dh.div_ceil(2), 1);
        }
        let sub = self.hand.queue.submit([enc.finish()]);
        self.hand
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(sub),
                timeout: Some(std::time::Duration::from_secs(2)),
            })
            .map_err(err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! The GPU's NV12 drawing against the CPU's bilinear scaler (`scale::bilinear_planes`,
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
        let (at, bytes) = slot_layout(sizes);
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
        let pic = GpuPicture {
            buffer: Arc::new(buffer),
            planes: at,
        };
        (pic, planes)
    }

    /// `pic` drawn as NV12 of `dw` × `dh` on the GPU, read back: Y, then CbCr pairs.
    fn drawn(
        hand: &GpuHandIn,
        draw: &Nv12Draw,
        pic: &GpuPicture,
        (dw, dh): (u32, u32),
    ) -> Vec<Vec<u8>> {
        let pitch = nv12_pitch(dw);
        let out = Arc::new(hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: nv12_size(dh, pitch),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        }));
        draw.draw(pic, &out, (dw, dh), pitch).unwrap();
        let (cw, ch) = (dw.div_ceil(2), dh.div_ceil(2));
        let plane = |offset, width, height| PlaneAt {
            offset,
            row_bytes: pitch,
            width,
            height,
        };
        GpuPicture {
            buffer: out,
            planes: vec![
                plane(0, dw, dh),
                plane(u64::from(pitch) * u64::from(dh), 2 * cw, ch),
            ],
        }
        .read_planes(hand)
        .unwrap()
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
            eprintln!("no GPU here: not tested");
            return;
        };
        let draw = Nv12Draw::new(&hand);
        let mut seed = 5u32;
        // (source, its chroma: 4:2:0 or 4:2:2, the encoder's size)
        let cases = [
            ((1920u32, 1080u32), false, (1280u32, 720u32)),
            ((1280, 720), true, (1920, 1080)),
            ((1920, 1080), true, (1920, 1080)),
            ((1920, 1080), false, (1920, 1080)),
            ((37, 9), false, (50, 15)),
        ];
        for ((sw, sh), four22, (dw, dh)) in cases {
            let sc = (sw.div_ceil(2), if four22 { sh } else { sh.div_ceil(2) });
            let (pic, src) = source(&hand, &[(sw, sh), sc, sc], &mut seed);
            let gpu = drawn(&hand, &draw, &pic, (dw, dh));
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
