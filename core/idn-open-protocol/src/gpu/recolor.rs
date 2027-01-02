//! Pictures on the GPU in other colours made BT.709 limited there, as
//! [`crate::color::to_bt709`] makes them on the CPU: another matrix or range on the samples
//! (the same terms and integer arithmetic, [`crate::color::recolor`]: the same samples,
//! the chroma's own rows kept), PQ and HLG tone-mapped ([`GpuToneMap`]) and made planes
//! again ([`crate::rgb_gpu::RgbToPlanes`], 4:2:2). The result has 8 bits a sample whatever
//! the picture had; one of 16 is rounded to them once, at the end.

use super::*;
use crate::color::{ColorConfig, Transfer, recolor};
use crate::rgb_gpu::RgbToPlanes;

const WGSL: &str = r#"
struct Job {
    // Width, height, chroma width, chroma rows.
    size: vec4<u32>,
    // Byte offsets of Y, Cb, Cr; picture rows to a chroma row.
    src_at: vec4<u32>,
    // Row bytes of Y, Cb, Cr; bytes a sample.
    src_row: vec4<u32>,
    // The result's, in words.
    dst_at: vec4<u32>,
    dst_row: vec4<u32>,
    // Luma's gain and offset, chroma into luma.
    luma: vec4<i32>,
    // Chroma: Cb's two terms, Cr's two.
    chroma: vec4<i32>,
};
@group(0) @binding(0) var<uniform> job: Job;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

// Sample x of the row at byte `row`, in 16ths of an 8-bit level: all of a sample's 8 bits, or
// 12 of its 16 (more of them than 32 bits have room for below).
fn rd(row: u32, x: u32) -> i32 {
    let i = row + x * job.src_row.w;
    let v = src[i >> 2u] >> ((i & 3u) * 8u);
    if job.src_row.w == 2u {
        return i32(min(((v & 0xFFFFu) + 8u) >> 4u, 4095u));
    }
    return i32((v & 0xFFu) << 4u);
}

// The terms' 16 bits of fraction and the samples' 4, rounded off together.
fn round20(v: i32) -> i32 {
    return (v + 524288) >> 20u;
}

// Four chroma samples of a row and the eight pixels on them, in each of its picture rows.
@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let cx0 = g.x * 4u;
    let cy = g.y;
    if cx0 >= job.size.z || cy >= job.size.w {
        return;
    }
    var add: array<i32, 4>;
    var cb = 0u;
    var cr = 0u;
    for (var i = 0u; i < 4u; i++) {
        let cx = min(cx0 + i, job.size.z - 1u);
        let u = rd(job.src_at.y + cy * job.src_row.y, cx) - 2048;
        let v = rd(job.src_at.z + cy * job.src_row.z, cx) - 2048;
        add[i] = u * job.luma.z + v * job.luma.w + job.luma.y * 16;
        let b = clamp(round20(u * job.chroma.x + v * job.chroma.y) + 128, 16, 240);
        let r = clamp(round20(u * job.chroma.z + v * job.chroma.w) + 128, 16, 240);
        cb |= u32(b) << (8u * i);
        cr |= u32(r) << (8u * i);
    }
    dst[job.dst_at.y + cy * job.dst_row.y + g.x] = cb;
    dst[job.dst_at.z + cy * job.dst_row.z + g.x] = cr;
    for (var k = 0u; k < job.src_at.w; k++) {
        let y = cy * job.src_at.w + k;
        if y >= job.size.y {
            return;
        }
        for (var word = 0u; word < 2u; word++) {
            var out = 0u;
            for (var i = 0u; i < 4u; i++) {
                let n = word * 4u + i;
                let x = min(g.x * 8u + n, job.size.x - 1u);
                let l = rd(job.src_at.x + y * job.src_row.x, x);
                let s = clamp(round20(l * job.luma.x + add[n / 2u]), 16, 235);
                out |= u32(s) << (8u * i);
            }
            dst[job.dst_at.x + y * job.dst_row.x + g.x * 2u + word] = out;
        }
    }
}
"#;

/// Makes pictures on one device BT.709 limited (the module's description); keeps its
/// buffers between pictures. One per source: each part is made when first needed.
pub struct GpuRecolor {
    hand: GpuHandIn,
    planes: Option<(wgpu::ComputePipeline, wgpu::BindGroupLayout)>,
    hdr: Option<(GpuToneMap, RgbToPlanes)>,
    out: Buffers,
}

impl GpuRecolor {
    /// One for `hand`'s device, nothing made yet.
    pub fn new(hand: &GpuHandIn) -> GpuRecolor {
        GpuRecolor {
            hand: hand.clone(),
            planes: None,
            hdr: None,
            out: Buffers::new(
                "recoloured",
                wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                4,
            ),
        }
    }

    /// Whether it is for `hand`'s device.
    pub fn is_for(&self, hand: &GpuHandIn) -> bool {
        self.hand.device == hand.device
    }

    /// `picture` (Y, Cb, Cr, 4:2:2 or 4:2:0, 8 or 16 bits a sample, in the colours `from`
    /// says) as BT.709 limited SDR of 8 bits in a buffer of its own. The work is submitted, not
    /// waited for: what uses the result on this queue comes after it. An error: this picture is
    /// the CPU's ([`crate::color::to_bt709`]).
    pub fn to_bt709(&mut self, picture: &GpuPicture, from: &ColorConfig) -> io::Result<GpuPicture> {
        let [yp, cbp, crp] = picture.planes[..] else {
            return Err(unsupported("recolour: not three planes"));
        };
        let halves = cbp.width == yp.width.div_ceil(2)
            && (cbp.height == yp.height || cbp.height == yp.height.div_ceil(2))
            && (crp.width, crp.height) == (cbp.width, cbp.height);
        if yp.width == 0 || yp.height == 0 || !halves {
            return Err(unsupported("recolour: planes of another layout"));
        }
        if from.transfer != Transfer::Sdr {
            return self.tone_mapped(picture, (yp.width, yp.height), from);
        }
        let end = [yp, cbp, crp]
            .iter()
            .map(|p| p.offset + u64::from(p.row_bytes) * u64::from(p.height))
            .max()
            .unwrap_or(0);
        let sample = picture.desc.depth.bytes();
        let whole = |p: &PlaneAt| {
            p.offset.is_multiple_of(u64::from(sample)) && p.row_bytes.is_multiple_of(sample)
        };
        if ![yp, cbp, crp].iter().all(whole) {
            return Err(unsupported("recolour: samples not on their own size"));
        }
        let d = &self.hand.device;
        let (planes, bytes) = slot_layout(
            &[yp, cbp, crp].map(|p: PlaneAt| (p.width, p.height)),
            Depth::Eight,
        );
        let lim = d.limits();
        let most = lim.max_storage_buffer_binding_size.min(lim.max_buffer_size);
        if end > picture.buffer.size() || picture.buffer.size() > most || bytes > most {
            return Err(unsupported("recolour: more than the GPU's buffers take"));
        }
        let (pipeline, layout) = self.planes.get_or_insert_with(|| {
            compute_pipeline(
                d,
                "recolour",
                WGSL,
                &[Bind::Uniform, Bind::Read, Bind::Write],
            )
        });
        let out = self.out.get(d, bytes);
        let down = if cbp.height < yp.height { 2 } else { 1 };
        let t = recolor::terms(from.matrix, from.limited);
        let at = |p: &PlaneAt| (p.offset / 4) as u32;
        let words = [
            [yp.width, yp.height, cbp.width, cbp.height],
            [yp.offset as u32, cbp.offset as u32, crp.offset as u32, down],
            [yp.row_bytes, cbp.row_bytes, crp.row_bytes, sample],
            [at(&planes[0]), at(&planes[1]), at(&planes[2]), 0],
            [
                planes[0].row_bytes / 4,
                planes[1].row_bytes / 4,
                planes[2].row_bytes / 4,
                0,
            ],
            [t.y, t.add, t.m[0], t.m[1]].map(|v| v as u32),
            [t.m[2], t.m[3], t.m[4], t.m[5]].map(|v| v as u32),
        ];
        let mut u: Vec<u8> = Vec::with_capacity(112);
        for v in words.as_flattened() {
            u.extend_from_slice(&v.to_le_bytes());
        }
        // (Its own for each picture: several may be under way.)
        let params = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("recolour"),
            size: u.len() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: true,
        });
        params
            .slice(..)
            .get_mapped_range_mut()
            .map_err(|e| io::Error::other(format!("recolour: {e}")))?
            .copy_from_slice(&u);
        params.unmap();
        let group = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("recolour"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: picture.buffer.as_entire_binding(),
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
            pass.dispatch_workgroups(cbp.width.div_ceil(4).div_ceil(64), cbp.height, 1);
        }
        self.hand.queue.submit([enc.finish()]);
        Ok(GpuPicture::eight(out, planes))
    }

    /// An HDR picture tone-mapped, and its RGBA made planes.
    fn tone_mapped(
        &mut self,
        picture: &GpuPicture,
        (w, h): (u32, u32),
        from: &ColorConfig,
    ) -> io::Result<GpuPicture> {
        if self.hdr.is_none() {
            let tone = GpuToneMap::new(&self.hand).map_err(io::Error::other)?;
            self.hdr = Some((tone, RgbToPlanes::new(&self.hand)));
        }
        let (tone, rgb) = self.hdr.as_mut().expect("made above");
        let rgba = tone.tone_map(&self.hand, picture, w, h, from)?;
        rgb.convert_on_gpu(&rgba, w as usize, h as usize, &ColorConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Matrix, Primaries, tests::hdr_test_picture, to_bt709};
    use crate::shq::{Fourcc, Plane};

    /// `planes` on the GPU as a slot has them.
    fn up(hand: &GpuHandIn, planes: &[Plane]) -> GpuPicture {
        let sizes: Vec<(u32, u32)> = planes
            .iter()
            .map(|p| (p.width as u32, p.height as u32))
            .collect();
        let (at, bytes) = slot_layout(&sizes, Depth::Eight);
        let mut data = vec![0u8; bytes as usize];
        for (p, a) in planes.iter().zip(&at) {
            for (r, row) in p.data.chunks_exact(p.width).enumerate() {
                let o = a.offset as usize + r * a.row_bytes as usize;
                data[o..o + row.len()].copy_from_slice(row);
            }
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        GpuPicture::eight(std::sync::Arc::new(buffer), at)
    }

    /// Another matrix or range: the CPU's samples exactly, 4:2:2 and 4:2:0, odd sizes too.
    #[test]
    fn the_gpu_recolours_as_the_cpu_does() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let mut g = GpuRecolor::new(&hand);
        for (w, h, layout) in [
            (640usize, 36usize, Fourcc::Shq2),
            (639, 35, Fourcc::Shq2),
            (639, 35, Fourcc::Shq0),
        ] {
            let ch = if layout == Fourcc::Shq0 {
                h.div_ceil(2)
            } else {
                h
            };
            let src = hdr_test_picture(w, h, w.div_ceil(2), ch);
            for (matrix, limited) in [
                (Matrix::Bt601, true),
                (Matrix::Bt709, false),
                (Matrix::Bt2020, false),
            ] {
                let from = ColorConfig {
                    matrix,
                    limited,
                    ..ColorConfig::default()
                };
                let want = to_bt709(&src, w, h, layout, &from);
                let got = g.to_bt709(&up(&hand, &src), &from).unwrap();
                let back = got.read_planes(&hand).unwrap();
                for k in 0..3 {
                    assert!(back[k] == want[k].data, "{layout:?} {matrix:?} plane {k}");
                }
            }
        }
    }

    /// 16 bits a sample: an 8-bit picture's samples in them give the same bytes; with a
    /// fraction, what the sums give rounded once.
    #[test]
    fn sixteen_bits_are_rounded_once() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let mut g = GpuRecolor::new(&hand);
        let (w, h) = (130usize, 6usize);
        let sizes = [(w, h), (w / 2, h), (w / 2, h)];
        let up16 = |sample: &dyn Fn(usize, usize) -> u16| {
            let at_sizes = sizes.map(|(w, h)| (w as u32, h as u32));
            let (at, bytes) = slot_layout(&at_sizes, Depth::Sixteen);
            let mut data = vec![0u8; bytes as usize];
            for (k, (a, (w, h))) in at.iter().zip(sizes).enumerate() {
                for i in 0..w * h {
                    let o = a.offset as usize + (i / w) * a.row_bytes as usize + 2 * (i % w);
                    data[o..o + 2].copy_from_slice(&sample(k, i).to_le_bytes());
                }
            }
            let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            hand.queue.write_buffer(&buffer, 0, &data);
            let mut p = GpuPicture::eight(std::sync::Arc::new(buffer), at);
            p.desc.depth = Depth::Sixteen;
            p
        };
        let from = ColorConfig {
            matrix: Matrix::Bt601,
            limited: false,
            ..ColorConfig::default()
        };
        let src = hdr_test_picture(w, h, w / 2, h);
        let eight = g.to_bt709(&up(&hand, &src), &from).expect("8 bits");
        let same = up16(&|k, i| u16::from(src[k].data[i]) << 8);
        let same = g.to_bt709(&same, &from).expect("16 bits");
        assert_eq!(same.desc.depth, Depth::Eight);
        assert!(same.read_planes(&hand).unwrap() == eight.read_planes(&hand).unwrap());

        // A grey ramp in steps of a 16th: black's level and the gain alone.
        let ramp = up16(&|k, i| {
            if k == 0 {
                0x2000 + i as u16 * 16
            } else {
                0x8000
            }
        });
        let made = g.to_bt709(&ramp, &from).expect("a ramp");
        let got = &made.read_planes(&hand).unwrap()[0];
        for (i, v) in got.iter().enumerate() {
            let level = 32.0 + i as f64 / 16.0;
            let want = 16.0 + level * 219.0 / 255.0;
            assert!((f64::from(*v) - want).abs() < 0.51, "{level}: {v}");
        }
        // HDR: tone-mapped from its 16 bits, as near the 8-bit one as the dither lets it be.
        let pq = ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: Primaries::Bt2020,
            transfer: Transfer::Pq,
            ..ColorConfig::default()
        };
        let grey = up16(&|k, _| if k == 0 { 110 << 8 } else { 0x8000 });
        let deep = g.to_bt709(&grey, &pq).expect("HDR");
        let grey = [(w, 110u8), (w / 2, 128), (w / 2, 128)].map(|(width, v)| Plane {
            width,
            height: h,
            data: vec![v; width * h],
        });
        let flat = g.to_bt709(&up(&hand, &grey), &pq).expect("HDR in 8 bits");
        let (deep, flat) = (
            deep.read_planes(&hand).unwrap(),
            flat.read_planes(&hand).unwrap(),
        );
        for k in 0..3 {
            let near = deep[k].iter().zip(&flat[k]);
            assert!(near.clone().all(|(a, b)| a.abs_diff(*b) <= 2), "plane {k}");
        }
    }

    /// PQ: near the CPU's tone map (floats there, tables here).
    #[test]
    fn an_hdr_picture_is_tone_mapped_near_the_cpus() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let (w, h) = (320usize, 32usize);
        let src = [(w, 143u8), (w / 2, 128), (w / 2, 128)].map(|(width, v)| Plane {
            width,
            height: h,
            data: vec![v; width * h],
        });
        let from = ColorConfig {
            matrix: Matrix::Bt2020,
            primaries: Primaries::Bt2020,
            transfer: Transfer::Pq,
            ..ColorConfig::default()
        };
        let want = to_bt709(&src, w, h, Fourcc::Shq2, &from);
        let got = GpuRecolor::new(&hand)
            .to_bt709(&up(&hand, &src), &from)
            .unwrap();
        let back = got.read_planes(&hand).unwrap();
        for k in 0..3 {
            let near = back[k].iter().zip(&want[k].data);
            assert!(near.clone().all(|(a, b)| a.abs_diff(*b) <= 3), "plane {k}");
        }
    }
}
