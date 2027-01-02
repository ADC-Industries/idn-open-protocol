//! Copying planes between buffers on the GPU, each plane's rows from one layout to another,
//! and from 16 bits a sample to 8.

use super::*;
use idn_common::sync::LockOk as _;

// Copying planes between buffers on the GPU, each plane's rows from the source's layout to
// the destination's: into a slot (the application's rows may be packed otherwise), or out
// of one into another program's own layout (the switcher's compositor, 4:2:0 to 4:2:2).

pub(super) const COPY_WGSL: &str = r#"
struct Plane { src_off: u32, src_row: u32, dst_off: u32, dst_row: u32, words: u32, rows: u32, half: u32, width: u32 };
struct Planes { p: array<Plane, 4> };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> planes: Planes;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let p = planes.p[g.z];
    if (g.x >= p.words || g.y >= p.rows) { return; }
    dst[p.dst_off + g.y * p.dst_row + g.x] = src[p.src_off + (g.y >> p.half) * p.src_row + g.x];
}
"#;

// The same from 16 bits a sample to 8, each rounded as `Plane16::to_8bit` rounds it: four
// samples a word written, two a word read.
pub(super) const NARROW_WGSL: &str = r#"
struct Plane { src_off: u32, src_row: u32, dst_off: u32, dst_row: u32, words: u32, rows: u32, half: u32, width: u32 };
struct Planes { p: array<Plane, 4> };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> planes: Planes;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let p = planes.p[g.z];
    if (g.x >= p.words || g.y >= p.rows) { return; }
    let row = p.src_off + (g.y >> p.half) * p.src_row;
    var word = 0u;
    for (var i = 0u; i < 4u; i = i + 1u) {
        let x = g.x * 4u + i;
        if (x >= p.width) { break; }
        let v = (src[row + (x >> 1u)] >> ((x & 1u) * 16u)) & 65535u;
        word = word | (min((v + 128u) >> 8u, 255u) << (i * 8u));
    }
    dst[p.dst_off + g.y * p.dst_row + g.x] = word;
}
"#;

/// Copies planes between two buffers of a device on the GPU, recorded into the caller's
/// command encoder.
pub struct PlaneCopy {
    pub(super) pipeline: wgpu::ComputePipeline,
    pub(super) layout: wgpu::BindGroupLayout,
}

/// One plane to copy: where it is in the source, where it goes, and whether each source
/// row serves two destination rows (4:2:0 chroma into a 4:2:2 picture; the destination's
/// `height` then twice the source's).
#[derive(Clone, Copy, Debug)]
pub struct PlaneJob {
    /// The plane in the source buffer.
    pub from: PlaneAt,
    /// Where it goes in the destination buffer.
    pub to: PlaneAt,
    /// Each source row written twice (4:2:0 chroma into 4:2:2).
    pub double_rows: bool,
}

impl PlaneCopy {
    /// Its pipeline on `device`.
    pub fn new(device: &wgpu::Device) -> PlaneCopy {
        let (pipeline, layout) = compute_pipeline(
            device,
            "gpu/1 plane copy",
            COPY_WGSL,
            &[Bind::Read, Bind::Write, Bind::Uniform],
        );
        PlaneCopy { pipeline, layout }
    }

    /// Records copying up to four planes of `src` into `dst`, 8 bits a sample (both buffers
    /// `STORAGE`; rows and starts on 4 bytes, each row's words fitting both rows). Its
    /// parameters go in a buffer of their own, so several copies may be recorded for one
    /// submission.
    pub fn encode(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        src: &wgpu::Buffer,
        dst: &wgpu::Buffer,
        jobs: &[PlaneJob],
    ) -> io::Result<()> {
        self.encode_as(device, enc, src, dst, jobs, Depth::Eight)
    }

    /// [`encode`](Self::encode) for planes whose samples are of `depth`, in both buffers.
    pub fn encode_as(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        src: &wgpu::Buffer,
        dst: &wgpu::Buffer,
        jobs: &[PlaneJob],
        depth: Depth,
    ) -> io::Result<()> {
        let pass = (&self.pipeline, &self.layout);
        record(pass, device, enc, (src, depth), (dst, depth), jobs)
    }
}

/// Rounds planes of 16-bit samples to 8 bits on the GPU, each sample exactly as on the CPU
/// ([`Plane16::to_8bit`](crate::shq::Plane16::to_8bit)): for whoever takes bytes only,
/// beside those that take the 16 bits.
pub struct PlaneNarrow {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    out: std::sync::Mutex<Buffers>,
}

// SAFETY: fields of the types checked with `BufferPool`, and std's Send + Sync.
unsafe impl Send for PlaneNarrow {}
// SAFETY: as above.
unsafe impl Sync for PlaneNarrow {}

impl PlaneNarrow {
    /// Its pipeline on `device`.
    pub fn new(device: &wgpu::Device) -> PlaneNarrow {
        let (pipeline, layout) = compute_pipeline(
            device,
            "gpu/1 to 8 bits",
            NARROW_WGSL,
            &[Bind::Read, Bind::Write, Bind::Uniform],
        );
        PlaneNarrow {
            pipeline,
            layout,
            out: std::sync::Mutex::new(Buffers::new(
                "gpu/1 in 8 bits",
                wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::STORAGE,
                4,
            )),
        }
    }

    /// As [`PlaneCopy::encode`], from planes of 16-bit samples in `src` to 8-bit ones in
    /// `dst`.
    pub fn encode(
        &self,
        device: &wgpu::Device,
        enc: &mut wgpu::CommandEncoder,
        src: &wgpu::Buffer,
        dst: &wgpu::Buffer,
        jobs: &[PlaneJob],
    ) -> io::Result<()> {
        let pass = (&self.pipeline, &self.layout);
        let (src, dst) = ((src, Depth::Sixteen), (dst, Depth::Eight));
        record(pass, device, enc, src, dst, jobs)
    }

    /// `pic` in 8 bits a sample, a picture of its own on the GPU laid out as [`slot_layout`]
    /// lays it, in `pic`'s colours; submitted (what is handed to the queue after it sees it
    /// done). An 8-bit picture is given back as it is.
    pub fn run(&self, hand: &GpuHandIn, pic: &GpuPicture) -> io::Result<GpuPicture> {
        if pic.desc.depth == Depth::Eight {
            return Ok(pic.clone());
        }
        let sizes: Vec<(u32, u32)> = pic.planes.iter().map(|p| (p.width, p.height)).collect();
        let (planes, bytes) = slot_layout(&sizes, Depth::Eight);
        let buffer = self.out.lock_ok().get(&hand.device, bytes);
        let mut enc = hand.device.create_command_encoder(&Default::default());
        let jobs = plane_jobs(&pic.planes, &planes)?;
        self.encode(&hand.device, &mut enc, &pic.buffer, &buffer, &jobs)?;
        hand.queue.submit([enc.finish()]);
        let desc = PictureDesc {
            depth: Depth::Eight,
            bits: 8,
            ..pic.desc
        };
        Ok(GpuPicture::new(buffer, planes, desc))
    }
}

/// Plane after plane of `from` into those of `to`.
pub(super) fn plane_jobs(from: &[PlaneAt], to: &[PlaneAt]) -> io::Result<Vec<PlaneJob>> {
    if from.len() != to.len() {
        return Err(io::Error::other("gpu/1: planes"));
    }
    let one = |(&from, &to): (&PlaneAt, &PlaneAt)| PlaneJob {
        from,
        to,
        double_rows: false,
    };
    Ok(from.iter().zip(to).map(one).collect())
}

/// Records `pass` (a pipeline of this file and its layout) over `jobs`, each buffer given
/// with what its samples are kept in.
fn record(
    pass: (&wgpu::ComputePipeline, &wgpu::BindGroupLayout),
    device: &wgpu::Device,
    enc: &mut wgpu::CommandEncoder,
    (src, src_depth): (&wgpu::Buffer, Depth),
    (dst, dst_depth): (&wgpu::Buffer, Depth),
    jobs: &[PlaneJob],
) -> io::Result<()> {
    let (pipeline, layout) = pass;
    if jobs.is_empty() || jobs.len() > 4 {
        return Err(io::Error::other("gpu/1: planes"));
    }
    let mut words = [0u32; 32];
    let (mut max_words, mut max_rows) = (0u32, 0u32);
    for (k, j) in jobs.iter().enumerate() {
        let (f, t) = (j.from, j.to);
        // (Words a row takes: read, and written. A sender's own numbers may be here.)
        let row_words = |depth: Depth| f.width.saturating_mul(depth.bytes()).div_ceil(4);
        let (read, w) = (row_words(src_depth), row_words(dst_depth));
        let rows = if j.double_rows {
            f.height * 2
        } else {
            f.height
        }
        .min(t.height);
        if !f.offset.is_multiple_of(4)
            || !t.offset.is_multiple_of(4)
            || !f.row_bytes.is_multiple_of(4)
            || !t.row_bytes.is_multiple_of(4)
            || f.row_bytes / 4 < read
            || t.row_bytes / 4 < w
            || f.width != t.width
            || f.offset + f.row_bytes as u64 * f.height as u64 > src.size()
            || t.offset + t.row_bytes as u64 * rows as u64 > dst.size()
        {
            return Err(io::Error::other("gpu/1: a plane outside its buffer"));
        }
        words[k * 8..k * 8 + 8].copy_from_slice(&[
            (f.offset / 4) as u32,
            f.row_bytes / 4,
            (t.offset / 4) as u32,
            t.row_bytes / 4,
            w,
            rows,
            u32::from(j.double_rows),
            f.width,
        ]);
        max_words = max_words.max(w);
        max_rows = max_rows.max(rows);
    }
    let params = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("gpu/1 plane copy"),
        size: 4 * 32,
        usage: wgpu::BufferUsages::UNIFORM,
        mapped_at_creation: true,
    });
    {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        params
            .slice(..)
            .get_mapped_range_mut()
            .map_err(|e| io::Error::other(format!("gpu/1: {e}")))?
            .copy_from_slice(&bytes);
    }
    params.unmap();
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: src.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: dst.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: params.as_entire_binding(),
            },
        ],
    });
    let mut pass = enc.begin_compute_pass(&Default::default());
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &group, &[]);
    pass.dispatch_workgroups(max_words.div_ceil(64), max_rows, jobs.len() as u32);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shq::Plane16;

    /// A buffer with `data` in it, for a picture.
    fn upload(hand: &GpuHandIn, data: &[u8]) -> std::sync::Arc<wgpu::Buffer> {
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: data.len() as u64,
            usage: wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, data);
        std::sync::Arc::new(buffer)
    }

    /// Planes of 16-bit samples, and the same in a buffer whose rows are packed to 4 bytes.
    fn sixteen(hand: &GpuHandIn, sizes: &[(u32, u32)]) -> (Vec<Plane16>, GpuPicture) {
        let (mut planes, mut at, mut data) = (Vec::new(), Vec::new(), Vec::new());
        for (k, &(w, h)) in sizes.iter().enumerate() {
            let row_bytes = (w * 2).next_multiple_of(4);
            at.push(PlaneAt {
                offset: data.len() as u64,
                row_bytes,
                width: w,
                height: h,
            });
            let mut samples = Vec::new();
            for i in 0..w * h {
                // (The ends, and both sides of where the rounding turns, among them.)
                let v = [0, 127, 128, 0x10ff, 0xff7f, 0xff80, 0xffff, i * 977 % 65536];
                samples.push(v[(i as usize + k) % 8] as u16);
            }
            for row in samples.chunks(w as usize) {
                let from = data.len();
                row.iter().for_each(|v| data.extend(v.to_le_bytes()));
                // (What pads a row must not get into the picture.)
                data.resize(from + row_bytes as usize, 0xee);
            }
            planes.push(Plane16 {
                width: w as usize,
                height: h as usize,
                data: samples,
            });
        }
        let mut pic = GpuPicture::eight(upload(hand, &data), at);
        (pic.desc.depth, pic.desc.bits) = (Depth::Sixteen, 16);
        (planes, pic)
    }

    /// 16 bits to 8 on the GPU is what the CPU makes of them, at sizes that end anywhere in
    /// a word; an 8-bit picture is given back untouched.
    #[test]
    fn rounding_on_the_gpu_is_the_cpus() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let narrow = PlaneNarrow::new(&hand.device);
        for w in [2u32, 5, 6, 7, 130, 641] {
            let sizes = [(w, 9), (w.div_ceil(2), 9), (w.div_ceil(2), 9)];
            let (planes, pic) = sixteen(&hand, &sizes);
            let out = narrow.run(&hand, &pic).expect("narrowed");
            assert_eq!((out.desc.depth, out.desc.bits), (Depth::Eight, 8));
            assert_eq!(out.desc.layout, pic.desc.layout);
            let got = out.read_planes(&hand).expect("read back");
            for (k, p) in planes.iter().enumerate() {
                assert_eq!(got[k], p.to_8bit().data, "plane {k}, {w} wide");
            }
            let same = narrow.run(&hand, &out).expect("as it is");
            assert!(std::sync::Arc::ptr_eq(&same.buffer, &out.buffer));
        }
    }

    /// 16-bit planes copied to another layout are the same samples; taken for 8-bit ones
    /// only half of each row would come over.
    #[test]
    fn sixteen_bit_planes_are_copied_whole() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let sizes = [(131, 4), (66, 4), (66, 4)];
        let (planes, pic) = sixteen(&hand, &sizes);
        let (to, bytes) = slot_layout(&sizes, Depth::Sixteen);
        let buffer = upload(&hand, &vec![0; bytes as usize]);
        let mut enc = hand.device.create_command_encoder(&Default::default());
        let copy = PlaneCopy::new(&hand.device);
        let jobs = plane_jobs(&pic.planes, &to).expect("as many planes");
        copy.encode_as(
            &hand.device,
            &mut enc,
            &pic.buffer,
            &buffer,
            &jobs,
            Depth::Sixteen,
        )
        .expect("recorded");
        hand.queue.submit([enc.finish()]);
        let out = GpuPicture::new(buffer, to, pic.desc);
        let got = out
            .read_planes16_kept(&hand, &ReadBuffers::default())
            .expect("read back");
        for (k, p) in planes.iter().enumerate() {
            assert_eq!(got[k], p.data, "plane {k}");
        }
        // Rows of one byte a sample are too short for two.
        let (eight, _) = slot_layout(&[(300, 4)], Depth::Eight);
        let jobs = plane_jobs(&eight, &eight).expect("one plane");
        let mut enc = hand.device.create_command_encoder(&Default::default());
        let (src, dst) = (&*pic.buffer, &*out.buffer);
        assert!(
            copy.encode_as(&hand.device, &mut enc, src, dst, &jobs, Depth::Sixteen)
                .is_err()
        );
    }
}
