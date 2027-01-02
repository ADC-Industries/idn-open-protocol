//! A picture on the application's GPU written straight into a VA-API encoder's input
//! surface (spec/extensions/idn-extensions.md §E.27): the surface exported as DMA-BUF, its
//! Y and interleaved CbCr planes imported into the application's Vulkan device as render
//! targets (once per surface of the encoder's pool), and drawn from the picture's planar
//! Y'CbCr, scaled to the encoder's size on the way (bilinear, averaged below half size;
//! 4:2:2 or 4:2:0 in, NV12 out, or P010 for an encoder of 10 bits). Nothing
//! comes to the CPU's memory: a 2160p recording read 17 MB back and wrote 12 MB into the
//! surface each frame before, and converted it to NV12 on the CPU.

use crate::dmabuf::{Shape, import};
use crate::ffi;
use crate::gpu_convert::err;
use crate::surfaces::Surfaces;
use ffmpeg_sys_next as ff;
use idn_open_protocol::gpu::{self, Bind, GpuHandIn, GpuPicture};
use idn_open_protocol::picture::Depth;
use std::io;

const DRAW_WGSL: &str = r#"
struct P { yoff: u32, yrow: u32, sw: u32, sh: u32, cboff: u32, croff: u32, crow: u32, scw: u32, sch: u32, dw: u32, dh: u32, pad: u32 };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<uniform> p: P;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

@fragment
fn fs_y(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let fx = pos.x * f32(p.sw) / f32(p.dw) - 0.5;
    let fy = pos.y * f32(p.sh) / f32(p.dh) - 0.5;
    let sx = f32(p.sw) / f32(p.dw);
    let sy = f32(p.sh) / f32(p.dh);
    return vec4<f32>(sample(p.yoff, p.yrow, p.sw, p.sh, fx, fy, sx, sy) / 255.0, 0.0, 0.0, 1.0);
}

@fragment
fn fs_c(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let cw = f32((p.dw + 1u) / 2u);
    let ch = f32((p.dh + 1u) / 2u);
    let fx = pos.x * f32(p.scw) / cw - 0.5;
    let fy = pos.y * f32(p.sch) / ch - 0.5;
    let sx = f32(p.scw) / cw;
    let sy = f32(p.sch) / ch;
    return vec4<f32>(
        sample(p.cboff, p.crow, p.scw, p.sch, fx, fy, sx, sy) / 255.0,
        sample(p.croff, p.crow, p.scw, p.sch, fx, fy, sx, sy) / 255.0,
        0.0,
        1.0,
    );
}
"#;

/// As [`DRAW_WGSL`], for P010's planes: targets of whole numbers, no driver's rounding
/// between.
const DRAW10_WGSL: &str = r#"
struct P { yoff: u32, yrow: u32, sw: u32, sh: u32, cboff: u32, croff: u32, crow: u32, scw: u32, sch: u32, dw: u32, dh: u32, wide: u32 };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<uniform> p: P;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    return vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

@fragment
fn fs_y(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<u32> {
    return vec4<u32>(luma(u32(pos.x), u32(pos.y)), 0u, 0u, 1u);
}

@fragment
fn fs_c(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<u32> {
    let x = u32(pos.x);
    let y = u32(pos.y);
    return vec4<u32>(chroma(p.cboff, x, y), chroma(p.croff, x, y), 0u, 1u);
}
"#;

/// The textures a surface's Y and CbCr planes are imported as.
fn plane_formats(surface: Depth) -> (wgpu::TextureFormat, wgpu::TextureFormat) {
    use wgpu::TextureFormat as F;
    match surface {
        Depth::Eight => (F::R8Unorm, F::Rg8Unorm),
        // (No optional feature of the device's, as R16Unorm would be.)
        Depth::Sixteen => (F::R16Uint, F::Rg16Uint),
    }
}

pub(crate) struct VaWriter {
    // (First: let go before the rest.)
    /// Each surface's Y and CbCr planes as render targets, by surface.
    surfaces: Surfaces<usize, (wgpu::Texture, wgpu::Texture)>,
    hand: GpuHandIn,
    /// The encoder's surfaces: NV12 (8 bits), or P010.
    surface: Depth,
    luma: wgpu::RenderPipeline,
    chroma: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
}

// SAFETY: wgpu's types are Send and Sync; the surfaces' pool's reference is FFmpeg's
// refcounted buffer (`BufferRef`, Send), used only by the writer's owner (the encoder).
unsafe impl Send for VaWriter {}

impl VaWriter {
    /// On `hand`'s device, which must import DMA-BUF; for surfaces of NV12, or of P010
    /// ([`Depth::Sixteen`]).
    pub(crate) fn new(hand: &GpuHandIn, surface: Depth) -> io::Result<VaWriter> {
        if !idn_open_protocol::gpu::imports_dmabuf(&hand.device) {
            return Err(err("this device doesn't import DMA-BUF"));
        }
        let d = &hand.device;
        let label = "into the encoder";
        let own = match surface {
            Depth::Eight => DRAW_WGSL,
            Depth::Sixteen => DRAW10_WGSL,
        };
        let module = gpu::shader(d, label, super::shader(own, surface));
        let layout = gpu::bind_layout(
            d,
            Some(label),
            &[
                (Bind::Read, wgpu::ShaderStages::FRAGMENT),
                (Bind::Uniform, wgpu::ShaderStages::FRAGMENT),
            ],
        );
        let pipeline = |fs: &str, format| {
            let target = wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            };
            gpu::render_pipeline(d, label, &module, &layout, fs, target)
        };
        let (y, c) = plane_formats(surface);
        let luma = pipeline("fs_y", y);
        let chroma = pipeline("fs_c", c);
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("into the encoder"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Ok(VaWriter {
            surfaces: Surfaces::new(),
            hand: hand.clone(),
            surface,
            luma,
            chroma,
            layout,
            params,
        })
    }

    /// `pic` drawn into the encoder's surface `hw` (VA-API, NV12 or P010 as the writer is
    /// for) of `size`, the GPU done with it on return.
    pub(crate) fn write(
        &mut self,
        hw: &ffi::Frame,
        pic: &GpuPicture,
        (dw, dh): (usize, usize),
    ) -> io::Result<()> {
        let (dw, dh) = (dw as u32, dh as u32);
        let mut words = super::sample_params(pic, (dw, dh), self.surface)?.to_vec();
        words.push(super::wide(pic));
        // SAFETY: FFmpeg calls on a live surface; the DRM mapping lives until the GPU's
        // work on it is waited for.
        unsafe {
            let f = hw.0;
            let frames = (*f).hw_frames_ctx;
            if frames.is_null() {
                return Err(err("a surface without its frames"));
            }
            self.surfaces.of_pool(frames);
            // The surface: VA-API's id (`data[3]`), else the frame's image (a Vulkan
            // frame's `AVVkFrame`, `data[0]`): Vulkan Video's frames are written the same way.
            let surface = if (*f).data[3].is_null() {
                (*f).data[0] as usize
            } else {
                (*f).data[3] as usize
            };
            let m = ffi::Frame::new()?;
            (*m.0).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            let flags = ff::AV_HWFRAME_MAP_READ as i32 | ff::AV_HWFRAME_MAP_WRITE as i32;
            if ff::av_hwframe_map(m.0, f, flags) < 0 {
                return Err(err("mapping an encoder surface as DMA-BUF"));
            }
            let (hand, of) = (&self.hand, self.surface);
            let (ty, tc) = self.surfaces.get(surface, || {
                let d = &*((*m.0).data[0] as *const ff::AVDRMFrameDescriptor);
                let (planes, shape, depth) = crate::dmabuf::planes(d)?;
                if (shape, depth) != (Shape::SemiPlanar, of) || planes.len() < 2 {
                    return Err(err(format!(
                        "an encoder surface laid out as {shape:?}, {depth:?} bits a sample"
                    )));
                }
                let (fy, fc) = plane_formats(of);
                let (cw, ch) = (dw.div_ceil(2), dh.div_ceil(2));
                let ty = import(hand, &planes[0], fy, (dw, dh), true)?;
                let tc = import(hand, &planes[1], fc, (cw, ch), true)?;
                Ok((ty, tc))
            })?;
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
                            resource: self.params.as_entire_binding(),
                        },
                    ],
                });
            let mut enc = self.hand.device.create_command_encoder(&Default::default());
            for (target, pipeline) in [(ty, &self.luma), (tc, &self.chroma)] {
                let view = target.create_view(&Default::default());
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("into the encoder"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            let sub = self.hand.queue.submit([enc.finish()]);
            super::wait(&self.hand, sub)?;
            drop(m);
        }
        Ok(())
    }
}
