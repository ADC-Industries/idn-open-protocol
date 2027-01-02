//! The linear working space on the GPU: a picture brought into it ([`ToWorking`]) and one made
//! from it ([`FromWorking`]). What it is, and why a picture that only goes in and out comes back
//! unchanged, is in `idn_open_protocol::color::linear`, whose sums both shaders do in `f32`.
//!
//! Light lies in a texture of half floats ([`Light`]), one for each picture, and is made only
//! when the picture is new. From one mix, as many pictures are made as are wanted: 8 bits or 16,
//! 4:2:2 or 4:2:0, and of an HDR program an SDR copy.
//!
//! Both only record into the caller's command encoder: nothing here submits or waits.

use idn_open_protocol::color::linear::{self, OutTerms, Shoulder, Space};
use idn_open_protocol::color::{AlphaMode, ColorConfig};
use idn_open_protocol::gpu::{Bind, GpuPicture, compute_pipeline};
use idn_open_protocol::picture::PictureDesc;
use wgpu::util::DeviceExt;

/// What light is kept in.
pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// A picture, or a mix of them, as light: 8 bytes a pixel.
pub(crate) struct Light {
    /// (The passes bind the view, which keeps it; read itself by tests.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub width: u32,
    pub height: u32,
}

impl Light {
    /// Room for `width` × `height`; `Err` when the device has no textures of that size.
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Result<Light, String> {
        let most = device.limits().max_texture_dimension_2d;
        if width == 0 || height == 0 || width > most || height > most {
            return Err(format!(
                "a working picture of {width}x{height}: the GPU's textures go up to {most}"
            ));
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("light"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            texture_binding_view_dimension: None,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        Ok(Light {
            texture,
            view,
            width,
            height,
        })
    }
}

/// How a picture's chroma is spread over its pixels on the way in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Chroma {
    /// Each sample over the pixels it covers: for a picture shown at its own size, which
    /// then comes out as it came.
    Repeated,
    /// Interpolated between samples: for a picture about to be scaled.
    Smooth,
}

/// In place of a transfer: the picture is levels, not colours (`to_working.wgsl`).
const LEVELS: u32 = 3;

/// Both shaders' `Job`: eight vec4 of 4-byte values.
const JOB_BYTES: usize = 128;

/// Where `picture`'s planes are, checked: none outside the buffer or in a form the shaders don't
/// read, rows and starts on `unit` bytes. Gives how far into the buffer they reach.
fn reach(device: &wgpu::Device, picture: &GpuPicture, unit: u32) -> Result<u64, String> {
    let desc = &picture.desc;
    let bad = |m: &str| {
        Err(format!(
            "linear light: a {}x{} picture {m}",
            desc.width, desc.height
        ))
    };
    let sizes = desc.plane_sizes();
    if desc.width == 0 || desc.height == 0 || picture.planes.len() < sizes.len() {
        return bad("without its planes");
    }
    let mut end = 0u64;
    for (p, &size) in picture.planes.iter().zip(&sizes) {
        if (p.width, p.height) != size {
            return bad("whose planes are of other sizes");
        }
        if u64::from(p.row_bytes) < u64::from(p.width) * u64::from(desc.depth.bytes())
            || !p.row_bytes.is_multiple_of(unit)
            || !p.offset.is_multiple_of(u64::from(unit))
        {
            return bad("whose rows lie in a way that can't be read");
        }
        end = end.max(p.offset + u64::from(p.row_bytes) * u64::from(p.height));
    }
    let end = end.next_multiple_of(4);
    if end > picture.buffer.size() || end > u64::from(u32::MAX) {
        return bad("with a plane outside its buffer");
    }
    if end > device.limits().max_storage_buffer_binding_size {
        return bad("larger than the GPU binds at once");
    }
    Ok(end)
}

/// Whether the way in can read `picture` where it lies.
pub(super) fn readable(device: &wgpu::Device, picture: &GpuPicture) -> bool {
    reach(device, picture, picture.desc.depth.bytes()).is_ok()
}

/// What a `Job` says of the picture in the buffer, the way in and the way out alike: its first
/// four vec4s. `reach` has looked at the planes.
fn placed(picture: &GpuPicture) -> [u32; 16] {
    let desc = &picture.desc;
    let mut w = [0u32; 16];
    for (k, p) in picture.planes.iter().take(4).enumerate() {
        w[k] = p.offset as u32;
        w[4 + k] = p.row_bytes;
    }
    let chroma = picture.planes[1];
    let (across, down) = linear::chroma_step(desc);
    w[8..12].copy_from_slice(&[desc.width, desc.height, chroma.width, chroma.height]);
    w[12..].copy_from_slice(&[across, down, desc.depth.bytes(), alpha_code(desc)]);
    w
}

/// The alpha as the shaders have it.
fn alpha_code(desc: &PictureDesc) -> u32 {
    match (desc.layout.has_alpha(), desc.color.wire_alpha) {
        (false, _) => 0,
        (true, AlphaMode::Straight) => 1,
        (true, AlphaMode::Premultiplied) => 2,
        (true, AlphaMode::Opaque) => 3,
    }
}

/// A `Job` in bytes.
fn job(placed: [u32; 16], how: [u32; 4], terms: [f64; 8], shoulder: Shoulder) -> Vec<u8> {
    let tone = [shoulder.knee, shoulder.peak, 0.0, 0.0];
    let job: Vec<u8> = placed
        .into_iter()
        .chain(how)
        .map(u32::to_le_bytes)
        .chain(terms.map(|v| (v as f32).to_le_bytes()))
        .chain(tone.map(f32::to_le_bytes))
        .flatten()
        .collect();
    debug_assert_eq!(job.len(), JOB_BYTES);
    job
}

/// The way in's `Job`.
fn job_in(picture: &GpuPicture, space: Space, chroma: Chroma, shoulder: Shoulder) -> Vec<u8> {
    let c: &ColorConfig = &picture.desc.color;
    let t = c.rgb_terms(1.0);
    let how = [
        linear::transfer_code(c.transfer),
        linear::primaries_code(c.primaries, space.primaries),
        u32::from(space.tones_in(c)),
        u32::from(chroma == Chroma::Smooth),
    ];
    let white = f64::from(c.sdr_white_nits);
    let terms = [t.y, t.black, t.cr_r, t.cb_g, t.cr_g, t.cb_b, white, 0.0];
    job(placed(picture), how, terms, shoulder)
}

/// The way in's `Job` for a picture's levels (`ToWorking::record_levels`).
fn job_levels(picture: &GpuPicture) -> Vec<u8> {
    let t = picture.desc.color.rgb_terms(1.0);
    let terms = [t.y, t.black, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let none = Shoulder::default();
    job(placed(picture), [LEVELS, 0, 0, 0], terms, none)
}

/// The way out's `Job`.
fn job_out(picture: &GpuPicture, space: Space, shoulder: Shoulder) -> Vec<u8> {
    let c: &ColorConfig = &picture.desc.color;
    let o = OutTerms::of(c);
    let how = [
        linear::transfer_code(c.transfer),
        linear::primaries_code(space.primaries, c.primaries),
        u32::from(space.tones_out(c)),
        0,
    ];
    let white = f64::from(c.sdr_white_nits);
    let kg = 1.0 - o.kr - o.kb;
    let terms = [o.kr, kg, o.kb, o.black, o.luma, o.chroma, white, 0.0];
    job(placed(picture), how, terms, shoulder)
}

/// One of the two passes: its pipeline and what it binds.
struct Pass {
    label: &'static str,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl Pass {
    fn new(device: &wgpu::Device, label: &'static str, source: &str, binds: &[Bind]) -> Pass {
        let (pipeline, layout) = compute_pipeline(device, label, linear::wgsl() + source, binds);
        Pass {
            label,
            pipeline,
            layout,
        }
    }

    /// Records it over `groups` workgroups, `job` and the two others bound in order.
    fn record(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        job: &[u8],
        others: [wgpu::BindingResource<'_>; 2],
        groups: (u32, u32),
    ) {
        let job = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(self.label),
            contents: job,
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let [one, two] = others;
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(self.label),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: job.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: one,
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: two,
                },
            ],
        });
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(self.label),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
    }
}

/// The picture's buffer as far as its planes reach.
fn planes_bound(picture: &GpuPicture, end: u64) -> wgpu::BindingResource<'_> {
    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
        buffer: &picture.buffer,
        offset: 0,
        size: wgpu::BufferSize::new(end),
    })
}

fn same_size(picture: &GpuPicture, light: &Light) -> Result<(), String> {
    let d = &picture.desc;
    if (d.width, d.height) == (light.width, light.height) {
        return Ok(());
    }
    Err(format!(
        "linear light: a {}x{} picture and one of {}x{}",
        d.width, d.height, light.width, light.height
    ))
}

/// Pictures into the working space (`to_working.wgsl`).
pub(crate) struct ToWorking(Pass);

impl ToWorking {
    /// Its pipeline on `device`.
    pub fn new(device: &wgpu::Device) -> ToWorking {
        ToWorking(Pass::new(
            device,
            "to linear light",
            include_str!("../to_working.wgsl"),
            &[Bind::Uniform, Bind::Read, Bind::Store(FORMAT)],
        ))
    }

    /// Records `picture` (its colours, depth and layout as its description says; its buffer
    /// `STORAGE`) going into `light`, of the same size. An HDR one is tone-mapped by `shoulder`
    /// where `space` is an SDR program's.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        picture: &GpuPicture,
        chroma: Chroma,
        space: Space,
        shoulder: Shoulder,
        light: &Light,
    ) -> Result<(), String> {
        let job = job_in(picture, space, chroma, shoulder);
        self.run(device, enc, picture, &job, light)
    }

    /// Records `picture`'s luma going into `light` as it is, black 0 and white 1, not as
    /// light: a picture that says where another shows (a luma wipe's pattern).
    pub fn record_levels(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        picture: &GpuPicture,
        light: &Light,
    ) -> Result<(), String> {
        self.run(device, enc, picture, &job_levels(picture), light)
    }

    fn run(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        picture: &GpuPicture,
        job: &[u8],
        light: &Light,
    ) -> Result<(), String> {
        same_size(picture, light)?;
        let end = reach(device, picture, picture.desc.depth.bytes())?;
        self.0.record(
            device,
            enc,
            job,
            [
                planes_bound(picture, end),
                wgpu::BindingResource::TextureView(&light.view),
            ],
            (light.width.div_ceil(8), light.height.div_ceil(8)),
        );
        Ok(())
    }
}

/// Pictures made from the working space (`from_working.wgsl`).
pub(crate) struct FromWorking(Pass);

impl FromWorking {
    /// Its pipeline on `device`.
    pub fn new(device: &wgpu::Device) -> FromWorking {
        FromWorking(Pass::new(
            device,
            "from linear light",
            include_str!("../from_working.wgsl"),
            &[Bind::Uniform, Bind::Texels, Bind::Write],
        ))
    }

    /// Records `light` being made into `picture`: what its description says, in its planes'
    /// places (rows and starts on 4 bytes, as `slot_layout` lays them; its buffer `STORAGE`),
    /// 8-bit samples dithered. Of an HDR program's light an SDR picture is tone-mapped by
    /// `shoulder`.
    pub fn record(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        light: &Light,
        space: Space,
        shoulder: Shoulder,
        picture: &GpuPicture,
    ) -> Result<(), String> {
        same_size(picture, light)?;
        let end = reach(device, picture, 4)?;
        self.0.record(
            device,
            enc,
            &job_out(picture, space, shoulder),
            [
                wgpu::BindingResource::TextureView(&light.view),
                planes_bound(picture, end),
            ],
            // (Eight pixels to an invocation, eight of those to a group.)
            (light.width.div_ceil(64), light.height.div_ceil(8)),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::sync::LockOk as _;
    use idn_open_protocol::color::{Matrix, Primaries, Transfer};
    use idn_open_protocol::gpu::{GpuHandIn, ReadBuffers, map_read, open_device, slot_layout};
    use idn_open_protocol::picture::Depth;
    use idn_open_protocol::shq::Fourcc;
    use std::sync::Arc;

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

    /// Both passes on this machine's GPU (a software one will do).
    struct Bench {
        hand: GpuHandIn,
        to: ToWorking,
        from: FromWorking,
    }

    impl Bench {
        fn new() -> Option<Bench> {
            let Some(hand) = open_device("test", true) else {
                idn_common::testing::skip("gpu", "no GPU here");
                return None;
            };
            let to = ToWorking::new(&hand.device);
            let from = FromWorking::new(&hand.device);
            Some(Bench { hand, to, from })
        }

        /// Room for a picture, laid out as slots are.
        fn room(&self, desc: PictureDesc) -> GpuPicture {
            let (planes, bytes) = slot_layout(&desc.plane_sizes(), desc.depth);
            let buffer = self.hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            GpuPicture::new(Arc::new(buffer), planes, desc)
        }

        /// A picture of these samples (16-bit words, an 8-bit one's `v` as `v << 8`).
        fn picture(&self, desc: PictureDesc, planes: &[Vec<u16>]) -> GpuPicture {
            let p = self.room(desc);
            let mut data = vec![0u8; p.buffer.size() as usize];
            for (at, samples) in p.planes.iter().zip(planes) {
                for (k, v) in samples.iter().enumerate() {
                    let (x, y) = (k % at.width as usize, k / at.width as usize);
                    let row = at.offset as usize + y * at.row_bytes as usize;
                    match desc.depth {
                        Depth::Eight => data[row + x] = (v >> 8) as u8,
                        Depth::Sixteen => {
                            data[row + 2 * x..row + 2 * x + 2].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
            }
            self.hand.queue.write_buffer(&p.buffer, 0, &data);
            p
        }

        fn light(&self, desc: &PictureDesc) -> Light {
            Light::new(&self.hand.device, desc.width, desc.height).expect("a texture")
        }

        /// `samples` into the working space.
        fn bring(
            &self,
            desc: PictureDesc,
            samples: &[Vec<u16>],
            chroma: Chroma,
            space: Space,
            shoulder: Shoulder,
        ) -> Light {
            let picture = self.picture(desc, samples);
            let light = self.light(&desc);
            let d = &self.hand.device;
            let mut enc = d.create_command_encoder(&Default::default());
            self.to
                .record(d, &mut enc, &picture, chroma, space, shoulder, &light)
                .expect("in");
            self.hand.queue.submit([enc.finish()]);
            light
        }

        /// The picture `desc` says, made from `light`: its samples as `picture` takes them.
        fn make(
            &self,
            light: &Light,
            desc: PictureDesc,
            space: Space,
            shoulder: Shoulder,
        ) -> Vec<Vec<u16>> {
            let picture = self.room(desc);
            let d = &self.hand.device;
            let mut enc = d.create_command_encoder(&Default::default());
            self.from
                .record(d, &mut enc, light, space, shoulder, &picture)
                .expect("out");
            self.hand.queue.submit([enc.finish()]);
            picture
                .read_planes16_kept(&self.hand, &ReadBuffers::default())
                .expect("read back")
        }

        /// The light itself, read back.
        fn read(&self, light: &Light) -> Vec<[f64; 4]> {
            let row = (light.width * 8).next_multiple_of(256);
            let d = &self.hand.device;
            let down = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: u64::from(row) * u64::from(light.height),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut enc = d.create_command_encoder(&Default::default());
            enc.copy_texture_to_buffer(
                light.texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &down,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: Some(light.height),
                    },
                },
                wgpu::Extent3d {
                    width: light.width,
                    height: light.height,
                    depth_or_array_layers: 1,
                },
            );
            let sub = self.hand.queue.submit([enc.finish()]);
            map_read(d, down.slice(..), sub).expect("mapped");
            let data = down.slice(..).get_mapped_range().expect("a range");
            let mut out = Vec::new();
            for line in data.chunks(row as usize) {
                for p in line[..light.width as usize * 8].as_chunks::<8>().0 {
                    out.push([0, 2, 4, 6].map(|k| from_half(u16::from_le_bytes([p[k], p[k + 1]]))));
                }
            }
            out
        }
    }

    /// A half float's value.
    fn from_half(v: u16) -> f64 {
        let e = i32::from((v >> 10) & 31);
        let m = f64::from(v & 1023);
        let size = match e {
            0 => m * 2f64.powi(-24),
            31 => f64::INFINITY,
            _ => (1024.0 + m) * 2f64.powi(e - 25),
        };
        if v >> 15 == 1 { -size } else { size }
    }

    /// Samples with no order to them, the same each time; opaque where there is alpha.
    fn samples(desc: &PictureDesc) -> Vec<Vec<u16>> {
        let mut s = 0x2545_f491u32;
        let mut planes: Vec<Vec<u16>> = desc
            .plane_sizes()
            .iter()
            .map(|&(w, h)| {
                (0..w * h)
                    .map(|_| {
                        s ^= s << 13;
                        s ^= s >> 17;
                        s ^= s << 5;
                        let v = (s >> 8) as u16;
                        match desc.depth {
                            Depth::Eight => v & 0xff00,
                            Depth::Sixteen => v,
                        }
                    })
                    .collect()
            })
            .collect();
        if let Some(a) = planes.get_mut(3) {
            a.fill(255 << 8);
        }
        planes
    }

    /// A picture of greys: these luma words, no colour.
    fn greys(desc: &PictureDesc, luma: Vec<u16>) -> Vec<Vec<u16>> {
        let mut planes = vec![luma];
        for &(w, h) in &desc.plane_sizes()[1..3] {
            planes.push(vec![128 << 8; (w * h) as usize]);
        }
        planes
    }

    /// The largest difference between two pictures' samples, in 8-bit levels.
    fn apart(a: &[Vec<u16>], b: &[Vec<u16>]) -> f64 {
        assert_eq!(a.len(), b.len());
        let mut most = 0;
        for (p, q) in a.iter().zip(b) {
            assert_eq!(p.len(), q.len());
            for (x, y) in p.iter().zip(q) {
                most = most.max(x.abs_diff(*y));
            }
        }
        f64::from(most) / 256.0
    }

    const LAYOUTS: [Fourcc; 5] = [
        Fourcc::Shq0,
        Fourcc::Shq2,
        Fourcc::Shq4,
        Fourcc::Shq7,
        Fourcc::Shq9,
    ];

    /// 8-bit pictures of any samples go in and come out to the bit, in every layout, at sizes
    /// that fill no whole word or group either.
    #[test]
    fn eight_bit_pictures_come_back_unchanged() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        for layout in LAYOUTS {
            for (w, h) in [(256, 8), (133, 7), (2, 2), (1, 1)] {
                let desc = PictureDesc::eight(layout, w, h);
                let from = samples(&desc);
                let light = b.bring(desc, &from, Chroma::Repeated, SDR, Shoulder::default());
                let got = b.make(&light, desc, SDR, Shoulder::default());
                assert_eq!(apart(&got, &from), 0.0, "{layout:?} {w}x{h}");
            }
        }
    }

    /// Every 8-bit and every legal 10-bit grey comes back, SDR, PQ and HLG, and so do colour
    /// bars.
    #[test]
    fn greys_and_bars_come_back() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        let there_and_back = |desc: PictureDesc, from: &[Vec<u16>], space| {
            let light = b.bring(desc, from, Chroma::Repeated, space, Shoulder::default());
            b.make(&light, desc, space, Shoulder::default())
        };
        let desc = PictureDesc::eight(Fourcc::Shq2, 256, 1);
        let from = greys(&desc, (0..256).map(|v| v << 8).collect());
        assert_eq!(there_and_back(desc, &from, SDR), from);

        for (color, space, codes) in [
            (ColorConfig::default(), SDR, 4..=1019u16),
            (hdr(Transfer::Pq), HDR, 64..=940),
            (hdr(Transfer::Hlg), HDR, 64..=940),
        ] {
            let desc = PictureDesc::sixteen(Fourcc::Shq2, codes.len() as u32, 1, 10);
            let desc = desc.with_color(color);
            let from = greys(&desc, codes.map(|v| v << 6).collect());
            let got = there_and_back(desc, &from, space);
            for (g, v) in got[0].iter().zip(&from[0]) {
                assert_eq!((g + 32) >> 6, v >> 6, "{:?}", color.transfer);
            }
        }

        // White, yellow, cyan, green, magenta, red, blue, black at three quarters.
        let bars = [
            [180, 128, 128],
            [168, 44, 136],
            [145, 147, 44],
            [134, 63, 52],
            [63, 193, 204],
            [51, 109, 212],
            [28, 212, 120],
            [16, 128, 128u16],
        ];
        let desc = PictureDesc::eight(Fourcc::Shq2, 64, 4);
        let from: Vec<Vec<u16>> = (0..3)
            .map(|k| {
                let bar = if k == 0 { 8 } else { 4 };
                (0..bar * 8 * 4)
                    .map(|i| bars[i % (bar * 8) / bar][k] << 8)
                    .collect()
            })
            .collect();
        assert_eq!(there_and_back(desc, &from, SDR), from);
    }

    /// Half the light of white is 180 in 8 bits (half the signal would be 126), and in a PQ
    /// program half that of SDR white is 510 in 10; a white title at half alpha is the former.
    #[test]
    fn half_the_light_is_the_right_grey() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        let desc = PictureDesc::eight(Fourcc::Shq2, 16, 8);
        let light = b.light(&desc);
        // 0.5 (and, for alpha, 1.0) as half floats.
        let texel = [0x3800u16, 0x3800, 0x3800, 0x3c00].map(u16::to_le_bytes);
        let data = texel.concat().repeat(16 * 8);
        b.hand.queue.write_texture(
            light.texture.as_image_copy(),
            &data,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(16 * 8),
                rows_per_image: Some(8),
            },
            wgpu::Extent3d {
                width: 16,
                height: 8,
                depth_or_array_layers: 1,
            },
        );
        let got = b.make(&light, desc, SDR, Shoulder::default());
        assert_eq!(got, greys(&desc, vec![180 << 8; 16 * 8]));
        let pq = PictureDesc::sixteen(Fourcc::Shq2, 16, 8, 10).with_color(hdr(Transfer::Pq));
        let got = b.make(&light, pq, HDR, Shoulder::default());
        assert!(got[0].iter().all(|v| (v + 32) >> 6 == 510), "{:?}", got[0]);

        let title = PictureDesc::sixteen(Fourcc::Shq9, 16, 8, 16);
        let mut planes = greys(&title, vec![235 << 8; 16 * 8]);
        // (Half of 255 levels.)
        planes.push(vec![255 << 7; 16 * 8]);
        let light = b.bring(title, &planes, Chroma::Repeated, SDR, Shoulder::default());
        // Multiplied by alpha it is the mix over black.
        let got = b.make(&light, desc, SDR, Shoulder::default());
        assert!(got[0].iter().all(|v| v >> 8 == 180), "{:?}", got[0]);
    }

    /// The light is the exact sums', within what half floats and the GPU's `f32` lose: each
    /// matrix, range, transfer and depth, chroma repeated and interpolated, alpha straight,
    /// multiplied and ignored, into SDR and HDR.
    #[test]
    fn light_is_what_the_exact_sums_make() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        let full = ColorConfig {
            matrix: Matrix::Bt601,
            limited: false,
            ..Default::default()
        };
        let alpha = |wire_alpha| ColorConfig {
            wire_alpha,
            ..Default::default()
        };
        let bent = Shoulder {
            knee: 0.6,
            ..Default::default()
        };
        for (layout, color) in [
            (Fourcc::Shq2, ColorConfig::default()),
            (Fourcc::Shq0, full),
            (Fourcc::Shq2, hdr(Transfer::Pq)),
            (Fourcc::Shq0, hdr(Transfer::Hlg)),
            (Fourcc::Shq7, alpha(AlphaMode::Straight)),
            (Fourcc::Shq9, alpha(AlphaMode::Premultiplied)),
            (Fourcc::Shq7, alpha(AlphaMode::Opaque)),
        ] {
            for desc in [
                PictureDesc::eight(layout, 35, 10),
                PictureDesc::sixteen(layout, 35, 10, 16),
            ] {
                let desc = desc.with_color(color);
                // (Kept off the ends, where PQ's curve is steepest.)
                let bits = match desc.depth {
                    Depth::Eight => 0xff00,
                    Depth::Sixteen => 0xffff,
                };
                let mut from = samples(&desc);
                for p in &mut from[..3] {
                    for v in p {
                        *v = (0x4000 + *v / 2) & bits;
                    }
                }
                if let Some(a) = from.get_mut(3) {
                    for (k, v) in a.iter_mut().enumerate() {
                        *v = [0, 64, 128, 255][k % 4] << 8;
                    }
                }
                for (chroma, space) in [(Chroma::Repeated, SDR), (Chroma::Smooth, HDR)] {
                    let light = b.bring(desc, &from, chroma, space, bent);
                    let want =
                        linear::picture_in(&desc, &from, space, bent, chroma == Chroma::Smooth);
                    for (k, (g, w)) in b.read(&light).iter().zip(&want).enumerate() {
                        // (By the pixel's brightest: a dark channel beside it is a difference
                        // of larger numbers.)
                        let most = w.iter().fold(0.01f64, |m, v| m.max(v.abs()));
                        for (g, w) in g.iter().zip(w) {
                            assert!(
                                (g - w).abs() <= 0.003 * most,
                                "{desc:?} {space:?} pixel {k}: {g} for {w}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// From one HDR mix: the program in PQ and HLG, in 4:2:2 and 4:2:0, and its SDR copies at 8
    /// bits and with alpha, each what the exact sums make of the same light.
    #[test]
    fn one_mix_makes_every_picture() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        let (w, h) = (37, 9);
        let source = PictureDesc::eight(Fourcc::Shq9, w, h);
        let mut from = samples(&source);
        for p in &mut from[..3] {
            for v in p {
                *v = (0x4000 + *v / 2) & 0xff00;
            }
        }
        for (k, v) in from[3].iter_mut().enumerate() {
            *v = [255, 128, 0, 255, 255][k % 5] << 8;
        }
        let light = b.bring(source, &from, Chroma::Repeated, HDR, Shoulder::default());
        let exact = b.read(&light);
        let multiplied = ColorConfig {
            wire_alpha: AlphaMode::Premultiplied,
            ..Default::default()
        };
        for (desc, within) in [
            (
                PictureDesc::sixteen(Fourcc::Shq2, w, h, 10).with_color(hdr(Transfer::Pq)),
                0.05,
            ),
            (
                PictureDesc::sixteen(Fourcc::Shq0, w, h, 10).with_color(hdr(Transfer::Hlg)),
                0.05,
            ),
            (PictureDesc::sixteen(Fourcc::Shq9, w, h, 16), 0.05),
            // (Dithered: a value on the pattern's edge may fall either way.)
            (PictureDesc::eight(Fourcc::Shq2, w, h), 1.0),
            (PictureDesc::eight(Fourcc::Shq0, w, h), 1.0),
            (PictureDesc::eight(Fourcc::Shq7, w, h), 1.0),
            (
                PictureDesc::eight(Fourcc::Shq7, w, h).with_color(multiplied),
                1.0,
            ),
        ] {
            let got = b.make(&light, desc, HDR, Shoulder::default());
            let want = linear::picture_out(&desc, &exact, HDR, Shoulder::default());
            let d = apart(&got, &want);
            assert!(d <= within, "{desc:?}: {d} levels apart");
        }
    }

    /// A ramp finer than 8 bits comes out in 8 with its level kept on average.
    #[test]
    fn a_fine_ramp_is_dithered() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        // Blocks of 8 × 8, each a 10-bit step above the last.
        let desc = PictureDesc::sixteen(Fourcc::Shq2, 512, 8, 10);
        let luma = (0..512 * 8).map(|i| (400 + (i % 512) / 8) << 6).collect();
        let from = greys(&desc, luma);
        let light = b.bring(desc, &from, Chroma::Repeated, SDR, Shoulder::default());
        let out = PictureDesc::eight(Fourcc::Shq2, 512, 8);
        let got = b.make(&light, out, SDR, Shoulder::default());
        for block in 0..64 {
            let sum: u32 = (0..8)
                .flat_map(|y| (0..8).map(move |x| y * 512 + block * 8 + x))
                .map(|i| u32::from(got[0][i] >> 8))
                .sum();
            let (mean, level) = (f64::from(sum) / 64.0, (400 + block) as f64 / 4.0);
            assert!((mean - level).abs() <= 0.25, "{level}: {mean}");
        }
    }

    /// A pattern's levels: its luma from 0 to 1, whatever its colour and alpha.
    #[test]
    fn levels_are_the_luma_as_it_is() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        let desc = PictureDesc::eight(Fourcc::Shq7, 220, 1);
        let mut from = samples(&desc);
        from[0] = (16..=235).map(|v| v << 8).collect();
        from[3].fill(0);
        let picture = b.picture(desc, &from);
        let light = b.light(&desc);
        let d = &b.hand.device;
        let mut enc = d.create_command_encoder(&Default::default());
        b.to.record_levels(d, &mut enc, &picture, &light)
            .expect("in");
        b.hand.queue.submit([enc.finish()]);
        for (k, p) in b.read(&light).iter().enumerate() {
            let want = k as f64 / 219.0;
            assert!(p[..3].iter().all(|v| (v - want).abs() < 1e-3), "{k}: {p:?}");
            assert_eq!(p[3], 1.0);
        }
    }

    /// What the passes can't do is an error, not a wrong picture: another size, planes past the
    /// buffer, rows the way out can't write.
    #[test]
    fn a_picture_that_doesnt_fit_is_refused() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(b) = Bench::new() else { return };
        let d = &b.hand.device;
        let desc = PictureDesc::eight(Fourcc::Shq2, 16, 8);
        let light = b.light(&desc);
        let mut enc = d.create_command_encoder(&Default::default());
        let mut both = |p: &GpuPicture| {
            let s = Shoulder::default();
            let to =
                b.to.record(d, &mut enc, p, Chroma::Repeated, SDR, s, &light);
            let from = b.from.record(d, &mut enc, &light, SDR, s, p);
            (to.is_ok(), from.is_ok())
        };
        let good = b.room(desc);
        assert_eq!(both(&good), (true, true));
        assert_eq!(both(&b.room(desc.sized(16, 9))), (false, false));
        let mut p = good.clone();
        p.planes[2].offset += 1 << 20;
        assert_eq!(both(&p), (false, false));
        let mut p = good.clone();
        p.planes.truncate(2);
        assert_eq!(both(&p), (false, false));
        // Packed rows of 6 bytes can be read, but not written.
        let narrow = PictureDesc::eight(Fourcc::Shq4, 6, 2);
        let light = b.light(&narrow);
        let mut p = b.room(narrow);
        for q in &mut p.planes {
            q.row_bytes = 6;
        }
        let s = Shoulder::default();
        b.to.record(d, &mut enc, &p, Chroma::Repeated, SDR, s, &light)
            .expect("read");
        assert!(b.from.record(d, &mut enc, &light, SDR, s, &p).is_err());
        assert!(Light::new(d, 0, 8).is_err());
        assert!(Light::new(d, d.limits().max_texture_dimension_2d + 1, 8).is_err());
    }
}
