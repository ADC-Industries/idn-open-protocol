//! A screen's picture (BGRA or RGBA, 8 bits) made planar 4:2:2 Y'CbCr on the GPU, with the
//! same fixed-point arithmetic as [`crate::color::bgra_to_planes`] (the same samples), into
//! a buffer laid out as a `gpu/1` slot is ([`crate::gpu::slot_layout`]). For a capture
//! whose pictures are taken on the GPU (SpeedHQ encoded there, a receiver on this machine
//! there: §E.27): only the RGB goes up, and the CPU neither converts nor encodes it.

use crate::color::ColorConfig;
use crate::gpu::{
    Bind, Buffers, GpuHandIn, GpuPicture, PlaneAt, Staging, compute_pipeline, slot_layout,
};
use crate::picture::Depth;
use std::io;
use std::sync::Arc;

/// The fixed-point RGB to Y'CbCr arithmetic of [`crate::color::bgra_to_planes`] in WGSL,
/// for every conversion on the GPU (this one, and pictures a desktop or a decoder left on
/// the GPU), so the same screen gives the same samples whichever way it went:
///
/// - `ycc_luma(k, c, lim)`: `k` the luma row of [`ycc_terms`] (three terms ×65536 and the
///   offset), `c` a pixel's R, G, B (0–255, in the terms' order), `lim` the range;
/// - `ycc_chroma(k, s, lim)`: `k` the Cb or Cr row, `s` the sum of the two pixels a
///   4:2:2 sample stands for (a lone last pixel added to itself).
pub const YCC_WGSL: &str = r#"
fn ycc_luma(k: vec4<i32>, c: vec3<i32>, lim: vec4<i32>) -> u32 {
    let v = ((k.x * c.x + k.y * c.y + k.z * c.z + 32768) >> 16u) + k.w;
    return u32(clamp(v, lim.x, lim.y));
}
fn ycc_chroma(k: vec4<i32>, s: vec3<i32>, lim: vec4<i32>) -> u32 {
    let v = ((k.x * s.x + k.y * s.y + k.z * s.z + 65536) >> 17u) + 128;
    return u32(clamp(v, lim.z, lim.w));
}
"#;

/// The terms [`YCC_WGSL`] takes for `cfg`, as four `vec4<i32>` in order: luma (three
/// terms and the offset), Cb, Cr (three terms each, then 0) and the range (Y's lowest
/// and highest, then the chroma's). `bgr`: the pixel's values come B, G, R.
pub fn ycc_terms(cfg: &ColorConfig, bgr: bool) -> [i32; 16] {
    let mut k = crate::color::coeffs(cfg);
    if bgr {
        for row in [&mut k.y, &mut k.cb, &mut k.cr] {
            row.swap(0, 2);
        }
    }
    let lim = if cfg.limited {
        [16, 235, 16, 240]
    } else {
        [0, 255, 0, 255]
    };
    [
        k.y[0], k.y[1], k.y[2], k.y_off, k.cb[0], k.cb[1], k.cb[2], 0, k.cr[0], k.cr[1], k.cr[2],
        0, lim[0], lim[1], lim[2], lim[3],
    ]
}

const WGSL: &str = r#"
struct P {
    w: u32, h: u32, stride: u32, y_off: u32,
    y_row: u32, cb_off: u32, c_row: u32, cr_off: u32,
    ky: vec4<i32>, kb: vec4<i32>, kr: vec4<i32>,
    lim: vec4<i32>,
};
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> p: P;

fn px(x: u32, y: u32) -> vec3<i32> {
    let v = src[y * p.stride + min(x, p.w - 1u)];
    return vec3<i32>(i32(v & 255u), i32((v >> 8u) & 255u), i32((v >> 16u) & 255u));
}

fn luma(c: vec3<i32>) -> u32 {
    return ycc_luma(p.ky, c, p.lim);
}

// Eight pixels of a row each: two words of luma, one of each chroma.
@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let x0 = g.x * 8u;
    let y = g.y;
    if x0 >= p.w || y >= p.h {
        return;
    }
    var yw = array<u32, 2>(0u, 0u);
    var cb = 0u;
    var cr = 0u;
    for (var i = 0u; i < 4u; i++) {
        let xa = x0 + 2u * i;
        let a = px(xa, y);
        let b = px(xa + 1u, y);
        let word = i / 2u;
        let sh = (i % 2u) * 16u;
        yw[word] |= (luma(a) | (luma(b) << 8u)) << sh;
        // (A last pixel alone counts twice: its own value.)
        var s = a + b;
        if xa + 1u >= p.w {
            s = a + a;
        }
        cb |= ycc_chroma(p.kb, s, p.lim) << (8u * i);
        cr |= ycc_chroma(p.kr, s, p.lim) << (8u * i);
    }
    let yi = p.y_off / 4u + y * p.y_row / 4u + g.x * 2u;
    dst[yi] = yw[0];
    dst[yi + 1u] = yw[1];
    dst[p.cb_off / 4u + y * p.c_row / 4u + g.x] = cb;
    dst[p.cr_off / 4u + y * p.c_row / 4u + g.x] = cr;
}
"#;

/// Makes RGB pictures planar on one device; keeps its buffers between pictures.
pub struct RgbToPlanes {
    hand: GpuHandIn,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    /// The picture's RGB on the GPU, packed rows.
    src: Option<wgpu::Buffer>,
    staging: Staging,
    /// Pictures handed out, taken back once nothing holds them.
    out: Buffers,
    size: (usize, usize),
}

impl RgbToPlanes {
    /// Its pipeline on `hand`'s device.
    pub fn new(hand: &GpuHandIn) -> RgbToPlanes {
        let d = &hand.device;
        let (pipeline, layout) = compute_pipeline(
            d,
            "RGB to planes",
            [YCC_WGSL, WGSL].concat(),
            &[Bind::Read, Bind::Write, Bind::Uniform],
        );
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("RGB to planes"),
            size: 96,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        RgbToPlanes {
            hand: hand.clone(),
            pipeline,
            layout,
            params,
            src: None,
            staging: Staging::new("RGB staging"),
            out: Buffers::new(
                "RGB as planes",
                wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                4,
            ),
            size: (0, 0),
        }
    }

    /// `data` (`height` rows `stride` bytes apart; BGRA, or RGBA with `bgr` false) as
    /// 4:2:2 planes (Y, Cb, Cr) on the GPU, as `cfg` says (matrix and range; alpha is
    /// dropped). The work is submitted, not waited for: what uses the picture on this
    /// queue comes after it.
    pub fn convert(
        &mut self,
        data: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        bgr: bool,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        let (w, h) = (width, height);
        if w == 0 || h == 0 || stride < w * 4 || data.len() < stride * (h - 1) + w * 4 {
            return Err(io::Error::other(
                "RGB to planes: a picture of the wrong shape",
            ));
        }
        let src_bytes = (w * h * 4) as u64;
        if self.size != (w, h) {
            self.size = (w, h);
            self.src = Some(self.hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("RGB up"),
                size: src_bytes,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let src = self.src.clone().expect("made above");
        let (out, planes, bind) = self.job(&src, (w, h), w as u32, bgr, cfg);
        // The RGB into a mapped staging buffer (rows packed), up, and converted.
        let row = w * 4;
        self.staging.upload(
            &self.hand,
            src_bytes,
            |dst| {
                if stride == row {
                    dst.copy_from_slice(&data[..row * h]);
                } else {
                    for y in 0..h {
                        dst.slice(y * row..(y + 1) * row)
                            .copy_from_slice(&data[y * stride..y * stride + row]);
                    }
                }
                true
            },
            |enc, up| {
                enc.copy_buffer_to_buffer(up, 0, &src, 0, src_bytes);
                let mut pass = enc.begin_compute_pass(&Default::default());
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups((w as u32).div_ceil(8).div_ceil(64), h as u32, 1);
            },
        )?;
        Ok(GpuPicture::eight(out, planes).with_color(*cfg))
    }

    /// A `width` × `height` RGBA picture already on the GPU (one plane, rows a multiple of
    /// 4 bytes, from its buffer's start: [`crate::gpu::GpuToneMap`]'s) as 4:2:2 planes
    /// there, as [`convert`](Self::convert) makes them.
    pub fn convert_on_gpu(
        &mut self,
        rgba: &GpuPicture,
        width: usize,
        height: usize,
        cfg: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        rgba.needs_eight("RGB to planes")?;
        let fits = rgba.planes.first().is_some_and(|p| {
            p.offset == 0
                && p.row_bytes as usize >= width * 4
                && p.row_bytes.is_multiple_of(4)
                && p.row_bytes as u64 * height as u64 <= rgba.buffer.size()
        });
        if width == 0 || height == 0 || !fits {
            return Err(io::Error::other(
                "RGB to planes: a picture of the wrong shape",
            ));
        }
        let stride = rgba.planes[0].row_bytes / 4;
        let (out, planes, bind) = self.job(&rgba.buffer, (width, height), stride, false, cfg);
        let mut enc = self.hand.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            let across = (width as u32).div_ceil(8).div_ceil(64);
            pass.dispatch_workgroups(across, height as u32, 1);
        }
        self.hand.queue.submit([enc.finish()]);
        Ok(GpuPicture::eight(out, planes).with_color(*cfg))
    }

    /// One conversion's parameters written (the next submission sees them), its result's
    /// buffer and planes, and what the shader binds. `stride`: pixels from row to row.
    fn job(
        &mut self,
        src: &wgpu::Buffer,
        (w, h): (usize, usize),
        stride: u32,
        bgr: bool,
        cfg: &ColorConfig,
    ) -> (Arc<wgpu::Buffer>, Vec<PlaneAt>, wgpu::BindGroup) {
        let d = &self.hand.device;
        let cw = w.div_ceil(2);
        let (planes, bytes) = slot_layout(
            &[
                (w as u32, h as u32),
                (cw as u32, h as u32),
                (cw as u32, h as u32),
            ],
            Depth::Eight,
        );
        let out = self.out.get(d, bytes);
        let mut words: Vec<u8> = Vec::with_capacity(96);
        for v in [
            w as u32,
            h as u32,
            stride,
            planes[0].offset as u32,
            planes[0].row_bytes,
            planes[1].offset as u32,
            planes[1].row_bytes,
            planes[2].offset as u32,
        ] {
            words.extend_from_slice(&v.to_le_bytes());
        }
        for v in ycc_terms(cfg, bgr) {
            words.extend_from_slice(&v.to_le_bytes());
        }
        self.hand.queue.write_buffer(&self.params, 0, &words);
        let bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("RGB to planes"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: src.as_entire_binding(),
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
        (out, planes, bind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{AlphaMode, bgra_to_planes, rgba_to_planes};
    use crate::shq::Fourcc;

    /// The same samples as the CPU's converter, BGRA and RGBA, an odd width and padded
    /// rows, limited and full range; pictures one after another through the staging.
    #[test]
    fn the_gpu_converts_as_the_cpu_does() {
        let Some(hand) = crate::gpu::open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let mut conv = RgbToPlanes::new(&hand);
        for (n, &(w, h, pad, bgr, limited)) in [
            (64usize, 8usize, 0usize, true, true),
            (37, 5, 12, true, true),
            (1917, 9, 4, false, true),
            (333, 7, 0, true, false),
            (333, 7, 0, true, false),
        ]
        .iter()
        .enumerate()
        {
            let stride = w * 4 + pad;
            let data: Vec<u8> = (0..stride * h)
                .map(|i| ((i * 7919 + n * 31) % 251) as u8)
                .collect();
            let cfg = ColorConfig {
                limited,
                ..Default::default()
            };
            let convert = if bgr { bgra_to_planes } else { rgba_to_planes };
            let want = convert(&data, w, h, stride, Fourcc::Shq2, AlphaMode::Opaque, &cfg);
            let got = conv.convert(&data, w, h, stride, bgr, &cfg).unwrap();
            let back = got.read_planes(&hand).unwrap();
            for k in 0..3 {
                assert_eq!(back[k], want[k].data, "picture {n}, plane {k}");
            }
        }
    }
}
