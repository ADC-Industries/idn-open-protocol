//! Pictures the GPU decoded, converted there into planar Y'CbCr laid out as `gpu/1`'s
//! slots are (spec/extensions/idn-extensions.md §E.27): the step VA-API's (`va_gpu`) and
//! Direct3D 12's (`d3d12_gpu`) decoded surfaces share, once each surface's planes are
//! textures on the application's device. Surfaces of bytes: [`Converter`]; of 16-bit samples:
//! [`DeepConverter`].

use idn_open_protocol::color::ColorConfig;
use idn_open_protocol::gpu::{Bind, GpuHandIn, GpuPicture, compute_pipeline, slot_layout};
use idn_open_protocol::picture::Depth;
#[cfg(any(target_os = "linux", test))]
use idn_open_protocol::picture::PictureDesc;
#[cfg(any(target_os = "linux", test))]
use idn_open_protocol::shq::Fourcc;
use std::io;
use std::sync::Arc;

pub(crate) fn err(m: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("pictures on the GPU: {m}"))
}

/// The parameters' bytes: twelve words, then four `vec4<i32>` of RGB terms.
const PARAM_BYTES: u64 = 12 * 4 + 16 * 4;

const CONVERT_WGSL: &str = r#"
struct P {
    w: u32, h: u32, cw: u32, ch: u32, yrow: u32, crow: u32, cb: u32, cr: u32, mode: u32, p1: u32, p2: u32, p3: u32,
    ky: vec4<i32>, kb: vec4<i32>, kr: vec4<i32>, lim: vec4<i32>,
};
@group(0) @binding(0) var t0: texture_2d<f32>;
@group(0) @binding(1) var t1: texture_2d<f32>;
@group(0) @binding(2) var t2: texture_2d<f32>;
@group(0) @binding(3) var<storage, read_write> dst: array<u32>;
@group(0) @binding(4) var<uniform> p: P;

fn byte(v: f32) -> u32 { return u32(round(clamp(v, 0.0, 1.0) * 255.0)); }

// RGB (mode 3: a screen's picture, BGRx or RGBx as a texture; R, G, B 0-255 whichever
// order its bytes are in), by the CPU's fixed-point arithmetic (`ycc_luma`,
// `ycc_chroma`: rgb_gpu::YCC_WGSL) with `p`'s terms: the CPU's samples.
fn rgb(x: u32, y: u32) -> vec3<i32> {
    let c = textureLoad(t0, vec2<i32>(i32(min(x, p.w - 1u)), i32(y)), 0).rgb;
    return vec3<i32>(round(c * 255.0));
}

// Luma at (x, y). Packed (YUYV, an RGBA texel per two pixels): Y0 in red, Y1 in blue.
fn luma(x: u32, y: u32) -> f32 {
    if (p.mode == 3u) {
        return f32(ycc_luma(p.ky, rgb(x, y), p.lim)) / 255.0;
    }
    if (p.mode == 2u) {
        let t = textureLoad(t0, vec2<i32>(i32(x / 2u), i32(y)), 0);
        return select(t.r, t.b, (x & 1u) == 1u);
    }
    return textureLoad(t0, vec2<i32>(i32(x), i32(y)), 0).r;
}

// Cb (`k` 1) or Cr (`k` 2) at chroma (x, y).
fn chroma(k: u32, x: u32, y: u32) -> f32 {
    if (p.mode == 3u) {
        // 4:2:2: the two pixels' sum (a lone last pixel twice: `rgb` stops at the edge).
        let s = rgb(2u * x, y) + rgb(2u * x + 1u, y);
        return f32(ycc_chroma(select(p.kr, p.kb, k == 1u), s, p.lim)) / 255.0;
    }
    let at = vec2<i32>(i32(x), i32(y));
    if (p.mode == 0u) {
        // Interleaved: the first byte (Cb) in red, the second (Cr) in green.
        let c = textureLoad(t1, at, 0);
        return select(c.g, c.r, k == 1u);
    }
    if (p.mode == 1u) {
        return select(textureLoad(t2, at, 0).r, textureLoad(t1, at, 0).r, k == 1u);
    }
    // Packed: Cb in green, Cr in alpha of the texel for pixels 2x, 2x+1.
    let t = textureLoad(t0, at, 0);
    return select(t.a, t.g, k == 1u);
}

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let x4 = g.x * 4u;
    let y = g.y;
    var word = 0u;
    if (g.z == 0u) {
        if (x4 >= p.w || y >= p.h) { return; }
        for (var i = 0u; i < 4u; i = i + 1u) {
            word = word | (byte(luma(min(x4 + i, p.w - 1u), y)) << (8u * i));
        }
        dst[y * p.yrow + g.x] = word;
    } else {
        if (x4 >= p.cw || y >= p.ch) { return; }
        for (var i = 0u; i < 4u; i = i + 1u) {
            word = word | (byte(chroma(g.z, min(x4 + i, p.cw - 1u), y)) << (8u * i));
        }
        let at = select(p.cr, p.cb, g.z == 1u);
        dst[at + y * p.crow + g.x] = word;
    }
}
"#;

/// As [`CONVERT_WGSL`], from a surface of 16-bit samples, the value in the upper bits (P010:
/// Y, then Cb and Cr interleaved), read as whole numbers: into 16 bits as they are, or into
/// bytes, each rounded as the CPU rounds it (`ffi::planes_of`).
#[cfg(any(target_os = "linux", test))]
const DEEP_WGSL: &str = r#"
struct P { w: u32, h: u32, cw: u32, ch: u32, yrow: u32, crow: u32, cb: u32, cr: u32, sixteen: u32, p1: u32, p2: u32, p3: u32 };
@group(0) @binding(0) var t0: texture_2d<u32>;
@group(0) @binding(1) var t1: texture_2d<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;
@group(0) @binding(3) var<uniform> p: P;

// Plane `k` (Y, Cb, Cr) at (x, y).
fn sample(k: u32, x: u32, y: u32) -> u32 {
    let at = vec2<i32>(i32(x), i32(y));
    if (k == 0u) { return textureLoad(t0, at, 0).r; }
    let c = textureLoad(t1, at, 0);
    return select(c.g, c.r, k == 1u);
}

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    // Samples in a word: two of 16 bits, or four bytes.
    let n = select(4u, 2u, p.sixteen == 1u);
    let first = g.x * n;
    var w = p.cw;
    var h = p.ch;
    var row = p.crow;
    var start = select(p.cr, p.cb, g.z == 1u);
    if (g.z == 0u) {
        w = p.w;
        h = p.h;
        row = p.yrow;
        start = 0u;
    }
    if (first >= w || g.y >= h) { return; }
    var word = 0u;
    for (var i = 0u; i < n; i = i + 1u) {
        let v = sample(g.z, min(first + i, w - 1u), g.y);
        if (p.sixteen == 1u) {
            word = word | (v << (16u * i));
        } else {
            word = word | (min((v + 128u) >> 8u, 255u) << (8u * i));
        }
    }
    dst[start + g.y * row + g.x] = word;
}
"#;

/// `pipeline` run with `group` over `x` × `y` × `z` workgroups, the GPU done with it on
/// return.
fn run(
    hand: &GpuHandIn,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    (x, y, z): (u32, u32, u32),
) -> io::Result<()> {
    let mut enc = hand.device.create_command_encoder(&Default::default());
    {
        let mut pass = enc.begin_compute_pass(&Default::default());
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, group, &[]);
        pass.dispatch_workgroups(x, y, z);
    }
    let sub = hand.queue.submit([enc.finish()]);
    hand.device
        .poll(wgpu::PollType::Wait {
            submission_index: sub,
            timeout: Some(std::time::Duration::from_secs(2)),
        })
        .map_err(err)?;
    Ok(())
}

/// The compute pass from a surface's plane textures to a slot-shaped buffer.
pub(crate) struct Converter {
    hand: GpuHandIn,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    /// Buffers handed out, taken back when no picture holds them.
    pool: idn_open_protocol::gpu::Buffers,
}

impl Converter {
    pub(crate) fn new(hand: &GpuHandIn) -> Converter {
        let d = &hand.device;
        let (pipeline, layout) = compute_pipeline(
            d,
            "decoded to planes",
            [idn_open_protocol::rgb_gpu::YCC_WGSL, CONVERT_WGSL].concat(),
            &[
                Bind::Texels,
                Bind::Texels,
                Bind::Texels,
                Bind::Write,
                Bind::Uniform,
            ],
        );
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("decoded to planes"),
            size: PARAM_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Converter {
            hand: hand.clone(),
            pipeline,
            layout,
            params,
            pool: idn_open_protocol::gpu::Buffers::new(
                "decoded on the GPU",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                6,
            ),
        }
    }

    fn buffer(&mut self, size: u64) -> Arc<wgpu::Buffer> {
        self.pool.get(&self.hand.device, size)
    }

    /// The planes in `tex` (Y; then chroma by `mode`: 0 interleaved Cb Cr in the second,
    /// 1 Cb and Cr in the second and third, 2 packed YUYV in the first; 3: RGB in the
    /// first, made 4:2:2 BT.709 limited range with the samples
    /// `color::rgba_to_planes` gives) into a picture of
    /// `size` with chroma `chroma`, the GPU done with it on return.
    pub(crate) fn convert(
        &mut self,
        tex: [&wgpu::TextureView; 3],
        mode: u32,
        (w, h): (u32, u32),
        (cw, ch): (u32, u32),
    ) -> io::Result<GpuPicture> {
        let (planes, bytes) = slot_layout(&[(w, h), (cw, ch), (cw, ch)], Depth::Eight);
        let out = self.buffer(bytes);
        let words = [
            w,
            h,
            cw,
            ch,
            planes[0].row_bytes / 4,
            planes[1].row_bytes / 4,
            (planes[1].offset / 4) as u32,
            (planes[2].offset / 4) as u32,
            mode,
            0,
            0,
            0,
        ];
        let mut bytes_p: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        // (Read in mode 3 only.)
        let terms = idn_open_protocol::rgb_gpu::ycc_terms(&ColorConfig::default(), false);
        bytes_p.extend(terms.iter().flat_map(|v| v.to_le_bytes()));
        let q = &self.hand.queue;
        q.write_buffer(&self.params, 0, &bytes_p);
        let view = |k: usize| wgpu::BindGroupEntry {
            binding: k as u32,
            resource: wgpu::BindingResource::TextureView(tex[k]),
        };
        let group = self
            .hand
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    view(0),
                    view(1),
                    view(2),
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: out.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: self.params.as_entire_binding(),
                    },
                ],
            });
        let groups = (w.div_ceil(4).div_ceil(64), h.max(ch), 3);
        run(&self.hand, &self.pipeline, &group, groups)?;
        // (The matrix and range of a decoded picture are the stream's, said beside it:
        // `colour_of`.)
        Ok(GpuPicture::eight(out, planes))
    }
}

/// As [`Converter`], for surfaces of 16-bit samples: made when the first one comes, few
/// videos having them.
#[cfg(any(target_os = "linux", test))]
pub(crate) struct DeepConverter {
    hand: GpuHandIn,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    params: wgpu::Buffer,
    /// Buffers handed out, taken back when no picture holds them.
    pool: idn_open_protocol::gpu::Buffers,
}

#[cfg(any(target_os = "linux", test))]
impl DeepConverter {
    /// How many of a sample's 16 bits mean something.
    const BITS: u8 = 10;

    pub(crate) fn new(hand: &GpuHandIn) -> DeepConverter {
        let d = &hand.device;
        let label = "decoded above 8 bits to planes";
        let (pipeline, layout) = compute_pipeline(
            d,
            label,
            DEEP_WGSL,
            &[
                Bind::TexelsUint,
                Bind::TexelsUint,
                Bind::Write,
                Bind::Uniform,
            ],
        );
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: 12 * 4,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        DeepConverter {
            hand: hand.clone(),
            pipeline,
            layout,
            params,
            pool: idn_open_protocol::gpu::Buffers::new(
                "decoded on the GPU",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                6,
            ),
        }
    }

    /// The 4:2:0 picture of `size` whose Y is in `y` (`R16Uint`) and Cb and Cr in `c`
    /// (`Rg16Uint`), in samples of `depth`, the GPU done with it on return: 16 bits as they
    /// are, or rounded to 8.
    pub(crate) fn convert(
        &mut self,
        y: &wgpu::TextureView,
        c: &wgpu::TextureView,
        (w, h): (u32, u32),
        depth: Depth,
    ) -> io::Result<GpuPicture> {
        let desc = match depth {
            Depth::Eight => PictureDesc::eight(Fourcc::Shq0, w, h),
            Depth::Sixteen => PictureDesc::sixteen(Fourcc::Shq0, w, h, Self::BITS),
        };
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), depth);
        let out = self.pool.get(&self.hand.device, bytes);
        let (cw, ch) = (planes[1].width, planes[1].height);
        let words = [
            w,
            h,
            cw,
            ch,
            planes[0].row_bytes / 4,
            planes[1].row_bytes / 4,
            (planes[1].offset / 4) as u32,
            (planes[2].offset / 4) as u32,
            u32::from(depth == Depth::Sixteen),
            0,
            0,
            0,
        ];
        let words: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.hand.queue.write_buffer(&self.params, 0, &words);
        let group = self
            .hand
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(y),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(c),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: out.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: self.params.as_entire_binding(),
                    },
                ],
            });
        // (A word is four bytes, or two samples of 16 bits.)
        let across = w.div_ceil(4 / depth.bytes()).div_ceil(64);
        run(&self.hand, &self.pipeline, &group, (across, h.max(ch), 3))?;
        Ok(GpuPicture::new(out, planes, desc))
    }
}

#[cfg(test)]
mod tests {
    //! Modes 0–2 (a decoded surface's planes as textures) against the CPU: NV12 and three
    //! planes against the CPU's decode path (`decode::from_ffmpeg`, what a picture
    //! downloaded from the GPU goes through), packed YUYV against its byte order (the CPU
    //! path takes no packed 4:2:2). The surfaces are plain textures uploaded here, so no
    //! VA-API or Direct3D 12 is needed; only a GPU.
    use super::*;
    use crate::ff::AVPixelFormat;

    /// Sizes tried: even, and odd (a lone last chroma sample, padded words).
    const SIZES: [(usize, usize); 2] = [(64, 36), (37, 9)];

    /// A texture of `format` and `size` holding `data` (rows packed).
    fn texture(
        hand: &GpuHandIn,
        format: wgpu::TextureFormat,
        (w, h): (usize, usize),
        texel: usize,
        data: &[u8],
    ) -> wgpu::TextureView {
        let size = wgpu::Extent3d {
            width: w as u32,
            height: h as u32,
            depth_or_array_layers: 1,
        };
        let tex = hand.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        hand.queue.write_texture(
            tex.as_image_copy(),
            data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some((w * texel) as u32),
                rows_per_image: Some(h as u32),
            },
            size,
        );
        tex.create_view(&Default::default())
    }

    /// Bytes that differ from plane to plane and from place to place.
    fn pattern(n: usize, seed: usize) -> Vec<u8> {
        (0..n)
            .map(|i| ((i * 31 + seed * 17 + i / 7) % 251) as u8)
            .collect()
    }

    /// The CPU's planes of a decoded picture (rows packed, stride = width).
    fn cpu_planes(
        format: AVPixelFormat,
        (w, h): (usize, usize),
        planes: [(&[u8], usize); 3],
    ) -> Vec<Vec<u8>> {
        let pic = crate::ffi::Picture {
            format,
            width: w,
            height: h,
            planes,
            color_range: 1,
            colorspace: 1,
            uncached: false,
        };
        let d = crate::decode::from_ffmpeg(pic).unwrap();
        d.planes.into_iter().map(|p| p.data).collect()
    }

    fn same(gpu: &[Vec<u8>], cpu: &[Vec<u8>], what: &str) {
        assert_eq!(gpu.len(), 3, "{what}: three planes");
        for (k, (g, c)) in gpu.iter().zip(cpu).enumerate() {
            assert_eq!(g.len(), c.len(), "{what}: plane {k}'s size");
            assert!(g == c, "{what}: plane {k} differs from the CPU's");
        }
    }

    #[test]
    fn decoded_planes_are_made_planar_on_the_gpu_as_on_the_cpu() {
        let Some(hand) = idn_open_protocol::gpu::open_device("gpu_convert test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        use wgpu::TextureFormat::{R8Unorm, Rg8Unorm, Rgba8Unorm};
        let mut conv = Converter::new(&hand);
        for (w, h) in SIZES {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let y = pattern(w * h, 1);

            let luma = texture(&hand, R8Unorm, (w, h), 1, &y);
            let (full, half) = ((w as u32, h as u32), (cw as u32, ch as u32));

            // Mode 0, NV12: Y, then Cb Cr interleaved.
            let cbcr = pattern(2 * cw * ch, 2);
            let c = texture(&hand, Rg8Unorm, (cw, ch), 2, &cbcr);
            let gpu = conv.convert([&luma, &c, &luma], 0, full, half).unwrap();
            let cpu = cpu_planes(
                AVPixelFormat::AV_PIX_FMT_NV12,
                (w, h),
                [(&y[..], w), (&cbcr[..], 2 * cw), (&[][..], 0)],
            );
            same(
                &gpu.read_planes(&hand).unwrap(),
                &cpu,
                &format!("NV12 {w}x{h}"),
            );

            // Mode 1, three planes (4:2:0).
            let (cb, cr) = (pattern(cw * ch, 3), pattern(cw * ch, 4));
            let (tb, tr) = (
                texture(&hand, R8Unorm, (cw, ch), 1, &cb),
                texture(&hand, R8Unorm, (cw, ch), 1, &cr),
            );
            let gpu = conv.convert([&luma, &tb, &tr], 1, full, half).unwrap();
            let cpu = cpu_planes(
                AVPixelFormat::AV_PIX_FMT_YUV420P,
                (w, h),
                [(&y[..], w), (&cb[..], cw), (&cr[..], cw)],
            );
            same(
                &gpu.read_planes(&hand).unwrap(),
                &cpu,
                &format!("three planes {w}x{h}"),
            );

            // Mode 2, packed YUYV (4:2:2): Y0 Cb Y1 Cr, a texel per two pixels.
            let packed = pattern(4 * cw * h, 5);
            let t = texture(&hand, Rgba8Unorm, (cw, h), 4, &packed);
            let gpu = conv
                .convert([&t, &t, &t], 2, full, (cw as u32, h as u32))
                .unwrap()
                .read_planes(&hand)
                .unwrap();
            same(
                &gpu,
                &yuyv_planes(&packed, (w, h)),
                &format!("YUYV {w}x{h}"),
            );
        }
    }

    /// A surface of 16-bit samples (P010) comes out of the GPU as it comes through memory, to
    /// the bit: in 16 bits, and rounded to 8 where nobody asked for more. Every bit pattern,
    /// not only those of 10 bits; odd sizes too.
    #[test]
    fn p010_is_made_planar_on_the_gpu_as_on_the_cpu() {
        let Some(hand) = idn_open_protocol::gpu::open_device("gpu_convert test", false) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        use wgpu::TextureFormat::{R16Uint, Rg16Uint};
        let mut conv = DeepConverter::new(&hand);
        for (w, h) in SIZES {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let mut y = pattern(2 * w * h, 1);
            // The ends of the range: rounding up at the top stays within a byte.
            y[..4].copy_from_slice(&[0xff, 0xff, 0x80, 0xff]);
            let cbcr = pattern(4 * cw * ch, 2);
            let ty = texture(&hand, R16Uint, (w, h), 2, &y);
            let tc = texture(&hand, Rg16Uint, (cw, ch), 4, &cbcr);
            let cpu = |deep: bool| {
                let pic = crate::ffi::Picture {
                    format: AVPixelFormat::AV_PIX_FMT_P010LE,
                    width: w,
                    height: h,
                    planes: [(&y[..], 2 * w), (&cbcr[..], 4 * cw), (&[][..], 0)],
                    color_range: 1,
                    colorspace: 1,
                    uncached: false,
                };
                crate::decode::from_ffmpeg_at(pic, deep).unwrap()
            };
            let mut gpu = |depth| {
                let size = (w as u32, h as u32);
                conv.convert(&ty, &tc, size, depth).unwrap()
            };
            let eight = gpu(Depth::Eight);
            assert_eq!(
                eight.desc,
                PictureDesc::eight(Fourcc::Shq0, w as u32, h as u32)
            );
            let want: Vec<Vec<u8>> = cpu(false).planes.into_iter().map(|p| p.data).collect();
            same(
                &eight.read_planes(&hand).unwrap(),
                &want,
                &format!("P010 {w}x{h} in 8 bits"),
            );
            let sixteen = gpu(Depth::Sixteen);
            assert_eq!(
                (sixteen.desc.depth, sixteen.desc.bits, sixteen.desc.layout),
                (Depth::Sixteen, 10, Fourcc::Shq0)
            );
            let got = sixteen
                .read_planes16_kept(&hand, &Default::default())
                .unwrap();
            let want = cpu(true).precise.unwrap();
            assert_eq!(got.len(), want.len());
            for (k, (g, c)) in got.iter().zip(&want).enumerate() {
                assert!(*g == c.data, "P010 {w}x{h} in 16 bits: plane {k}");
            }
        }
    }

    /// YUYV rows (`4 * ceil(w/2)` bytes each) as planes: Y at `w`, Cb and Cr at half.
    fn yuyv_planes(packed: &[u8], (w, h): (usize, usize)) -> Vec<Vec<u8>> {
        let cw = w.div_ceil(2);
        let (mut y, mut cb, mut cr) = (Vec::new(), Vec::new(), Vec::new());
        for row in packed.chunks_exact(4 * cw).take(h) {
            y.extend((0..w).map(|x| row[4 * (x / 2) + 2 * (x % 2)]));
            cb.extend(row.as_chunks::<4>().0.iter().map(|t| t[1]));
            cr.extend(row.as_chunks::<4>().0.iter().map(|t| t[3]));
        }
        vec![y, cb, cr]
    }
}
