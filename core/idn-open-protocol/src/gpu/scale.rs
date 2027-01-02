//! Shrinking a picture on the GPU by whole factors, as the CPU's area scaling does.

use super::*;
use idn_common::sync::LockOk as _;

// Shrinking a picture on the GPU by whole factors: each sample the rounded mean of its
// block, as the CPU's area scaling gives it (`scale::area`), for a receiver that asks for a
// smaller picture (the 640-wide proxy) of one that is on the GPU: shrunk and encoded there
// with no picture read back (a proxy of a 2160p program read it back each frame).

pub(super) const SHRINK_WGSL: &str = r#"
struct Plane { src_off: u32, src_row: u32, dst_off: u32, dst_row: u32, width: u32, rows: u32, fx: u32, fy: u32 };
struct Planes { p: array<Plane, 4> };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> planes: Planes;

fn sample(at: u32) -> u32 {
    return (src[at >> 2u] >> ((at & 3u) * 8u)) & 255u;
}

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let p = planes.p[g.z];
    if (g.x * 4u >= p.width || g.y >= p.rows) { return; }
    let n = p.fx * p.fy;
    var word = 0u;
    for (var i = 0u; i < 4u; i = i + 1u) {
        let x = g.x * 4u + i;
        if (x >= p.width) { break; }
        var sum = 0u;
        for (var j = 0u; j < p.fy; j = j + 1u) {
            let row = p.src_off * 4u + (g.y * p.fy + j) * p.src_row * 4u + x * p.fx;
            for (var k = 0u; k < p.fx; k = k + 1u) {
                sum = sum + sample(row + k);
            }
        }
        word = word | (((sum + n / 2u) / n) << (i * 8u));
    }
    dst[p.dst_off + g.y * p.dst_row + g.x] = word;
}
"#;

// Any smaller size: each sample the area mean of the source it covers, weighted by how
// much of each source sample is in it (as `scale::area`, in f32: within one step of it).
// Per output column and row its first source index and `span` weights, in `tabs`.
pub(super) const AREA_WGSL: &str = r#"
struct Plane { src_off: u32, src_row: u32, dst_off: u32, dst_row: u32, width: u32, rows: u32, col_tab: u32, row_tab: u32, span: u32, src_w: u32, src_h: u32, pad: u32 };
struct Planes { p: array<Plane, 4> };
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> planes: Planes;
@group(0) @binding(3) var<storage, read> tabs: array<u32>;

fn sample(at: u32) -> u32 {
    return (src[at >> 2u] >> ((at & 3u) * 8u)) & 255u;
}

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) g: vec3<u32>) {
    let p = planes.p[g.z];
    if (g.x * 4u >= p.width || g.y >= p.rows) { return; }
    let rb = p.row_tab + g.y * (p.span + 1u);
    let rfirst = tabs[rb];
    var word = 0u;
    for (var i = 0u; i < 4u; i = i + 1u) {
        let x = g.x * 4u + i;
        if (x >= p.width) { break; }
        let cb = p.col_tab + x * (p.span + 1u);
        let cfirst = tabs[cb];
        var sum = 0.0;
        for (var j = 0u; j < p.span; j = j + 1u) {
            let wr = bitcast<f32>(tabs[rb + 1u + j]);
            let row = rfirst + j;
            if (wr == 0.0 || row >= p.src_h) { continue; }
            let at = p.src_off * 4u + row * p.src_row * 4u;
            for (var k = 0u; k < p.span; k = k + 1u) {
                let wc = bitcast<f32>(tabs[cb + 1u + k]);
                let col = cfirst + k;
                if (wc == 0.0 || col >= p.src_w) { continue; }
                sum = sum + wr * wc * f32(sample(at + col));
            }
        }
        word = word | (u32(clamp(floor(sum + 0.5), 0.0, 255.0)) << (i * 8u));
    }
    dst[p.dst_off + g.y * p.dst_row + g.x] = word;
}
"#;

// Both shaders are written for bytes, four samples a word. For 16-bit samples the same
// arithmetic, two a word: what is told apart here, each piece as it stands in them.
const FOR_SIXTEEN: [(&str, &str); 6] = [
    ("at >> 2u", "at >> 1u"),
    ("(at & 3u) * 8u)) & 255u", "(at & 1u) * 16u)) & 65535u"),
    ("* 4u", "* 2u"),
    ("i < 4u", "i < 2u"),
    ("(i * 8u)", "(i * 16u)"),
    ("255.0", "65535.0"),
];

/// `wgsl` (one of the two shaders above) for samples of 16 bits.
fn for_sixteen(wgsl: &str) -> String {
    FOR_SIXTEEN
        .iter()
        .fold(wgsl.to_owned(), |s, (eight, sixteen)| {
            s.replace(eight, sixteen)
        })
}

/// The most source samples whose sum fits the whole-factor pass's 32 bits.
fn most_summed(depth: Depth) -> u32 {
    match depth {
        Depth::Eight => 1 << 24,
        Depth::Sixteen => 1 << 16,
    }
}

/// For each of `n` outputs over `max` source samples: its first source index, then `span`
/// weights (each source sample's share of it; they sum to 1), as `tabs` words; and the
/// span (the most source samples one covers).
pub(super) fn area_tab(n: u32, max: u32, span: u32) -> Vec<u32> {
    let s = max as f64 / n as f64;
    let mut out = Vec::with_capacity((n * (span + 1)) as usize);
    for i in 0..n {
        let (a, b) = (i as f64 * s, (i + 1) as f64 * s);
        let first = (a.floor() as u32).min(max - 1);
        out.push(first);
        for k in 0..span {
            let at = (first + k) as f64;
            let w = ((at + 1.0).min(b) - at.max(a)).max(0.0) / s;
            out.push((w as f32).to_bits());
        }
    }
    out
}

/// The most source samples an output covers, `n` outputs over `max`.
pub(super) fn area_span(n: u32, max: u32) -> u32 {
    let s = max as f64 / n as f64;
    (0..n)
        .map(|i| {
            let (a, b) = (i as f64 * s, (i + 1) as f64 * s);
            (b.ceil() as u32).min(max) - (a.floor() as u32).min(max - 1)
        })
        .max()
        .unwrap_or(1)
}

/// The any-size pass's parameters (`planes`) for planes `from` shrunk to `to`, its weights
/// (`tabs`), and the words and rows of the largest plane written, samples of `depth`.
fn area_tables(
    from: &[PlaneAt],
    to: &[PlaneAt],
    depth: Depth,
) -> ([u32; 48], Vec<u32>, (u32, u32)) {
    let mut words = [0u32; 48];
    let mut tabs: Vec<u32> = Vec::new();
    let (mut max_words, mut max_rows) = (0u32, 0u32);
    for (k, (f, t)) in from.iter().zip(to).enumerate() {
        let span = area_span(t.width, f.width).max(area_span(t.height, f.height));
        let col_tab = tabs.len() as u32;
        tabs.extend(area_tab(t.width, f.width, span));
        let row_tab = tabs.len() as u32;
        tabs.extend(area_tab(t.height, f.height, span));
        words[k * 12..k * 12 + 12].copy_from_slice(&[
            (f.offset / 4) as u32,
            f.row_bytes / 4,
            (t.offset / 4) as u32,
            t.row_bytes / 4,
            t.width,
            t.height,
            col_tab,
            row_tab,
            span,
            f.width,
            f.height,
            0,
        ]);
        max_words = max_words.max((t.width * depth.bytes()).div_ceil(4));
        max_rows = max_rows.max(t.height);
    }
    (words, tabs, (max_words, max_rows))
}

/// The any-size pass's tables on the GPU for planes `from` shrunk to `to`.
#[derive(Clone)]
struct AreaTables {
    from: Vec<PlaneAt>,
    to: Vec<PlaneAt>,
    /// (Small planes lie alike at both depths.)
    depth: Depth,
    params: wgpu::Buffer,
    weights: wgpu::Buffer,
    /// The words and rows of the largest plane written.
    largest: (u32, u32),
}

impl AreaTables {
    fn new(hand: &GpuHandIn, from: &[PlaneAt], to: &[PlaneAt], depth: Depth) -> AreaTables {
        let (words, tabs, largest) = area_tables(from, to, depth);
        let upload = |label, data: &[u32], usage| {
            let b = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: (data.len() * 4) as u64,
                usage: usage | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bytes: Vec<u8> = data.iter().flat_map(|w| w.to_le_bytes()).collect();
            hand.queue.write_buffer(&b, 0, &bytes);
            b
        };
        AreaTables {
            from: from.to_vec(),
            to: to.to_vec(),
            depth,
            params: upload("gpu/1 area", &words, wgpu::BufferUsages::UNIFORM),
            weights: upload("gpu/1 area weights", &tabs, wgpu::BufferUsages::STORAGE),
            largest,
        }
    }
}

/// Sizes a [`PlaneShrink`] keeps the any-size pass's tables of (a program's proxy and a
/// multiview's tiles, at a few sizes).
const AREAS_KEPT: usize = 8;

/// Shrinks a picture on the GPU per plane ([`PlaneShrink::run`]), of 8 or 16 bits a sample:
/// by whole factors, each sample exactly the CPU's; to any smaller size, within one step
/// of it.
pub struct PlaneShrink {
    pub(super) pipeline: wgpu::ComputePipeline,
    pub(super) layout: wgpu::BindGroupLayout,
    pub(super) area: wgpu::ComputePipeline,
    pub(super) area_layout: wgpu::BindGroupLayout,
    /// The two passes for 16-bit samples (whole factors, any size), made for the first
    /// picture that has them.
    sixteen: std::sync::OnceLock<[wgpu::ComputePipeline; 2]>,
    /// The any-size pass's tables of the sizes shrunk lately, the newest last.
    areas: std::sync::Mutex<Vec<AreaTables>>,
    pub(super) out: std::sync::Mutex<Buffers>,
}

impl PlaneShrink {
    /// The any-size pass's tables for planes `from` shrunk to `to`: those kept, else made
    /// (they were worked out and put in new buffers for every picture).
    fn area_for(
        &self,
        hand: &GpuHandIn,
        from: &[PlaneAt],
        to: &[PlaneAt],
        depth: Depth,
    ) -> AreaTables {
        let mut kept = self.areas.lock_ok();
        let same = |t: &AreaTables| t.from == from && t.to == to && t.depth == depth;
        let t = match kept.iter().position(same) {
            Some(k) => kept.remove(k),
            None => AreaTables::new(hand, from, to, depth),
        };
        if kept.len() >= AREAS_KEPT {
            kept.remove(0);
        }
        kept.push(t.clone());
        t
    }

    /// The passes for samples of `depth`: by whole factors, and to any size.
    fn passes(
        &self,
        device: &wgpu::Device,
        depth: Depth,
    ) -> (&wgpu::ComputePipeline, &wgpu::ComputePipeline) {
        if depth == Depth::Eight {
            return (&self.pipeline, &self.area);
        }
        let [whole, area] = self.sixteen.get_or_init(|| {
            let one = |label, wgsl, layout| {
                let [p] = compute_pipelines(device, label, for_sixteen(wgsl), layout, ["main"]);
                p
            };
            [
                one("gpu/1 shrink, 16 bits", SHRINK_WGSL, &self.layout),
                one("gpu/1 area, 16 bits", AREA_WGSL, &self.area_layout),
            ]
        });
        (whole, area)
    }

    /// [`run`](Self::run) for sizes that aren't whole factors: by area weights.
    pub(super) fn run_area(
        &self,
        hand: &GpuHandIn,
        pic: &GpuPicture,
        sizes: &[(u32, u32)],
    ) -> Option<GpuPicture> {
        let from = &pic.planes[..sizes.len().min(pic.planes.len())];
        if !Self::fits_any(from, sizes) {
            return None;
        }
        let depth = pic.desc.depth;
        let (to, bytes) = slot_layout(sizes, depth);
        if from
            .iter()
            .any(|f| f.offset + f.row_bytes as u64 * f.height as u64 > pic.buffer.size())
        {
            return None;
        }
        let device = &hand.device;
        let buffer = self.out.lock_ok().get(device, bytes);
        let t = self.area_for(hand, from, &to, depth);
        fn entry(binding: u32, b: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: b.as_entire_binding(),
            }
        }
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.area_layout,
            entries: &[
                entry(0, &pic.buffer),
                entry(1, &buffer),
                entry(2, &t.params),
                entry(3, &t.weights),
            ],
        });
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(self.passes(device, depth).1);
            pass.set_bind_group(0, &group, &[]);
            let (words, rows) = t.largest;
            pass.dispatch_workgroups(words.div_ceil(64), rows, from.len() as u32);
        }
        hand.queue.submit([enc.finish()]);
        Some(shrunk(buffer, to, pic))
    }
}

// SAFETY: fields of the types checked above (with BufferPool), and std's Send + Sync.
unsafe impl Send for PlaneShrink {}
// SAFETY: as above.
unsafe impl Sync for PlaneShrink {}

impl PlaneShrink {
    /// Its pipeline on `device`.
    pub fn new(device: &wgpu::Device) -> PlaneShrink {
        let (pipeline, layout) = compute_pipeline(
            device,
            "gpu/1 shrink",
            SHRINK_WGSL,
            &[Bind::Read, Bind::Write, Bind::Uniform],
        );
        // The any-size pass: the same, with the weights' table.
        let (area, area_layout) = compute_pipeline(
            device,
            "gpu/1 area",
            AREA_WGSL,
            &[Bind::Read, Bind::Write, Bind::Uniform, Bind::Read],
        );
        PlaneShrink {
            pipeline,
            layout,
            area,
            area_layout,
            sixteen: std::sync::OnceLock::new(),
            areas: Default::default(),
            out: std::sync::Mutex::new(Buffers::new(
                "gpu/1 shrunk",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                4,
            )),
        }
    }

    /// Whether `from` planes shrink to `sizes` at all (each no larger, rows and starts on
    /// 4 bytes): by whole factors or not.
    pub fn fits_any(from: &[PlaneAt], sizes: &[(u32, u32)]) -> bool {
        from.len() == sizes.len()
            && (1..=4).contains(&from.len())
            && from.iter().zip(sizes).all(|(f, &(w, h))| {
                w > 0
                    && h > 0
                    && w <= f.width
                    && h <= f.height
                    && f.offset % 4 == 0
                    && f.row_bytes % 4 == 0
            })
    }

    /// Whether `from` planes shrink to `sizes` by whole factors (each plane its own).
    pub fn fits(from: &[PlaneAt], sizes: &[(u32, u32)]) -> bool {
        from.len() == sizes.len()
            && (1..=4).contains(&from.len())
            && from.iter().zip(sizes).all(|(f, &(w, h))| {
                w > 0
                    && h > 0
                    && f.width % w == 0
                    && f.height % h == 0
                    && f.offset % 4 == 0
                    && f.row_bytes % 4 == 0
            })
    }

    /// `pic`'s planes shrunk to `sizes` (Y, Cb, Cr …; see [`fits_any`](Self::fits_any))
    /// into a picture of its own on the GPU, laid out as [`slot_layout`] lays them;
    /// submitted (what is recorded on the queue after it sees it done): by whole factors
    /// where they are, else by area weights; in `pic`'s colours, and of 16-bit samples where
    /// `pic` is. `None` where it can't.
    pub fn run(
        &self,
        hand: &GpuHandIn,
        pic: &GpuPicture,
        sizes: &[(u32, u32)],
    ) -> Option<GpuPicture> {
        let depth = pic.desc.depth;
        let from = &pic.planes[..sizes.len().min(pic.planes.len())];
        // (A block too large to be summed whole: by area weights, which are the same.)
        let summed = |(f, &(w, h)): (&PlaneAt, &(u32, u32))| {
            u64::from(f.width / w) * u64::from(f.height / h) <= u64::from(most_summed(depth))
        };
        if !Self::fits(from, sizes) || !from.iter().zip(sizes).all(summed) {
            return self.run_area(hand, pic, sizes);
        }
        let (to, bytes) = slot_layout(sizes, depth);
        let mut words = [0u32; 32];
        let (mut max_words, mut max_rows) = (0u32, 0u32);
        for (k, (f, t)) in from.iter().zip(&to).enumerate() {
            if f.offset + f.row_bytes as u64 * f.height as u64 > pic.buffer.size() {
                return None;
            }
            words[k * 8..k * 8 + 8].copy_from_slice(&[
                (f.offset / 4) as u32,
                f.row_bytes / 4,
                (t.offset / 4) as u32,
                t.row_bytes / 4,
                t.width,
                t.height,
                f.width / t.width,
                f.height / t.height,
            ]);
            max_words = max_words.max((t.width * depth.bytes()).div_ceil(4));
            max_rows = max_rows.max(t.height);
        }
        let device = &hand.device;
        let buffer = self.out.lock_ok().get(device, bytes);
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gpu/1 shrink"),
            size: 4 * 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bytes_of: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        hand.queue.write_buffer(&params, 0, &bytes_of);
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: pic.buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&Default::default());
            pass.set_pipeline(self.passes(device, depth).0);
            pass.set_bind_group(0, &group, &[]);
            pass.dispatch_workgroups(max_words.div_ceil(64), max_rows, from.len() as u32);
        }
        hand.queue.submit([enc.finish()]);
        Some(shrunk(buffer, to, pic))
    }
}

/// The picture `pic` shrunk to: its planes `to` in `buffer`, the rest as `pic` has it.
fn shrunk(buffer: std::sync::Arc<wgpu::Buffer>, to: Vec<PlaneAt>, pic: &GpuPicture) -> GpuPicture {
    let mut out = GpuPicture::eight(buffer, to).with_color(pic.desc.color);
    (out.desc.depth, out.desc.bits) = (pic.desc.depth, pic.desc.bits);
    out
}

/// Copies `from` planes of `src` into a slot laid out as `to`, submitted: samples as they
/// are, or 16-bit ones rounded to 8 (that pass made the first time).
pub(super) struct Repack(PlaneCopy, std::sync::OnceLock<PlaneNarrow>);

impl Repack {
    pub(super) fn new(device: &wgpu::Device) -> Repack {
        Repack(PlaneCopy::new(device), std::sync::OnceLock::new())
    }

    /// `src`'s and `dst`'s buffers are given with what their samples are kept in; 8 bits
    /// aren't made into 16.
    pub(super) fn run(
        &self,
        hand: &GpuHandIn,
        (src, src_depth): (&wgpu::Buffer, Depth),
        (dst, dst_depth): (&wgpu::Buffer, Depth),
        from: &[PlaneAt],
        to: &[PlaneAt],
    ) -> io::Result<Option<wgpu::SubmissionIndex>> {
        let jobs = plane_jobs(from, to)?;
        let device = &hand.device;
        let mut enc = device.create_command_encoder(&Default::default());
        match (src_depth, dst_depth) {
            (Depth::Sixteen, Depth::Eight) => {
                let narrow = self.1.get_or_init(|| PlaneNarrow::new(device));
                narrow.encode(device, &mut enc, src, dst, &jobs)?;
            }
            (a, b) if a == b => self.0.encode_as(device, &mut enc, src, dst, &jobs, a)?,
            _ => return Err(unsupported("gpu/1: 8-bit samples into a 16-bit slot")),
        }
        Ok(hand.queue.submit([enc.finish()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each plane's tables one after another: its columns' (a first index and `span`
    /// weights each), then its rows'; the weights of one output sum to 1.
    #[test]
    fn area_tables_lie_one_after_another() {
        let (from, _) = slot_layout(&[(1920, 1080), (960, 1080), (960, 1080)], Depth::Eight);
        let (to, _) = slot_layout(&[(1000, 562), (500, 562), (500, 562)], Depth::Eight);
        let (words, tabs, largest) = area_tables(&from, &to, Depth::Eight);
        assert_eq!(largest, (250, 562));
        // Two samples a word: as many tables, twice the words.
        let (_, wide, largest) = area_tables(&from, &to, Depth::Sixteen);
        assert_eq!((wide == tabs, largest), (true, (500, 562)));
        let mut at = 0u32;
        for (k, t) in to.iter().enumerate() {
            let p = &words[k * 12..k * 12 + 12];
            let (width, rows, span) = (p[4], p[5], p[8]);
            assert_eq!((width, rows), (t.width, t.height));
            assert_eq!((p[6], p[7]), (at, at + width * (span + 1)));
            at += (width + rows) * (span + 1);
            let first = &tabs[p[6] as usize..][..span as usize + 1];
            assert_eq!(first[0], 0);
            let sum: f32 = first[1..].iter().map(|w| f32::from_bits(*w)).sum();
            assert!((sum - 1.0).abs() < 1e-5, "{sum}");
        }
        assert_eq!(at as usize, tabs.len());
    }

    /// The tables of a pair of sizes are made once, those of the sizes used lately kept,
    /// and a picture shrunk with kept ones is the same.
    #[test]
    fn area_tables_are_kept_for_their_sizes() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let shrink = PlaneShrink::new(&hand.device);
        let (planes, bytes) = slot_layout(&[(100, 60), (50, 60), (50, 60)], Depth::Eight);
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let data: Vec<u8> = (0..bytes).map(|i| (i * 7 % 251) as u8).collect();
        hand.queue.write_buffer(&buffer, 0, &data);
        let pic = GpuPicture::eight(std::sync::Arc::new(buffer), planes);
        let small = |w: u32| {
            let sizes = [(w, 33), (w / 2, 33), (w / 2, 33)];
            let out = shrink.run(&hand, &pic, &sizes).expect("shrunk");
            out.read_planes(&hand).expect("read back")
        };
        let first = small(70);
        assert_eq!(first, small(70));
        assert_eq!(shrink.areas.lock_ok().len(), 1);
        let other = small(62);
        assert_eq!(shrink.areas.lock_ok().len(), 2);
        assert_eq!(first, small(70));
        assert_eq!(other, small(62));
        assert_eq!(shrink.areas.lock_ok().len(), 2);
        for w in 0..AREAS_KEPT as u32 {
            small(40 + 2 * w);
        }
        assert_eq!(shrink.areas.lock_ok().len(), AREAS_KEPT);
    }
    /// The shaders for 16 bits have nothing left of four samples a word.
    #[test]
    fn the_shaders_for_16_bits_read_two_samples_a_word() {
        for wgsl in [SHRINK_WGSL, AREA_WGSL] {
            let made = for_sixteen(wgsl);
            for left in ["4u", "8u", ">> 2u", "& 3u", "& 255u", ", 255.0"] {
                assert!(!made.contains(left), "{left} in {made}");
            }
            // (Each place there, as often as it was.)
            assert_eq!(made.matches("* 2u").count(), wgsl.matches("* 4u").count());
            assert_eq!(made.matches("65535u").count(), 1);
        }
        let area = for_sixteen(AREA_WGSL);
        assert_eq!(area.matches("65535.0").count(), 1);
        assert!(u64::from(most_summed(Depth::Sixteen)) * 65535 + (1 << 15) < 1 << 32);
        assert!(u64::from(most_summed(Depth::Eight)) * 255 + (1 << 23) < 1 << 32);
    }

    /// The mean of what each output sample covers, worked out here without the GPU.
    fn mean(p: &[u16], (w, h): (u32, u32), (tw, th): (u32, u32)) -> Vec<f64> {
        let (cols, rows) = (area_span(tw, w), area_span(th, h));
        let (ct, rt) = (area_tab(tw, w, cols), area_tab(th, h, rows));
        let weights = |tab: &[u32], n: u32, span: u32, max: u32| -> Vec<Vec<(u32, f64)>> {
            (0..n)
                .map(|i| {
                    let at = &tab[(i * (span + 1)) as usize..][..span as usize + 1];
                    let weight = |k: u32| f64::from(f32::from_bits(at[1 + k as usize]));
                    (0..span)
                        .map(|k| (at[0] + k, weight(k)))
                        .filter(|&(x, w)| x < max && w > 0.0)
                        .collect()
                })
                .collect()
        };
        let (ct, rt) = (weights(&ct, tw, cols, w), weights(&rt, th, rows, h));
        let mut out = Vec::new();
        for r in &rt {
            for c in &ct {
                let mut sum = 0.0;
                for &(y, wy) in r {
                    for &(x, wx) in c {
                        sum += wy * wx * f64::from(p[(y * w + x) as usize]);
                    }
                }
                out.push(sum);
            }
        }
        out
    }

    /// A 16-bit picture shrunk keeps its 16 bits: by whole factors the rounded mean of each
    /// block, to any size within one step of 65536. The same picture in bytes, of the same
    /// small layout, is not shrunk with its tables.
    #[test]
    fn sixteen_bit_pictures_are_shrunk_in_16_bits() {
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let sizes = [(96u32, 40u32), (48, 40), (48, 40)];
        let (at, bytes) = slot_layout(&sizes, Depth::Sixteen);
        let mut data = vec![0u8; bytes as usize];
        let mut planes = Vec::new();
        for (k, p) in at.iter().enumerate() {
            let mut samples = Vec::new();
            for i in 0..p.width * p.height {
                let v = ((i * 7919 + k as u32 * 101) % 65536) as u16;
                // (A white corner: a block's sum at its largest.)
                let white = i % p.width < 8 && i / p.width < 8;
                samples.push(if white { 0xffff } else { v });
            }
            for (y, row) in samples.chunks(p.width as usize).enumerate() {
                for (x, v) in row.iter().enumerate() {
                    let at = p.offset as usize + y * p.row_bytes as usize + 2 * x;
                    data[at..at + 2].copy_from_slice(&v.to_le_bytes());
                }
            }
            planes.push(samples);
        }
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        hand.queue.write_buffer(&buffer, 0, &data);
        let mut pic = GpuPicture::eight(std::sync::Arc::new(buffer), at);
        (pic.desc.depth, pic.desc.bits) = (Depth::Sixteen, 10);
        let shrink = PlaneShrink::new(&hand.device);
        for (small, most) in [
            ([(48, 20), (24, 20), (24, 20)], 0.5),
            ([(12, 5), (6, 5), (6, 5)], 0.5),
            ([(50, 21), (25, 21), (25, 21)], 1.5),
        ] {
            let out = shrink.run(&hand, &pic, &small).expect("shrunk");
            assert_eq!((out.desc.depth, out.desc.bits), (Depth::Sixteen, 10));
            let got = out
                .read_planes16_kept(&hand, &ReadBuffers::default())
                .expect("read back");
            for (k, samples) in planes.iter().enumerate() {
                let want = mean(samples, sizes[k], small[k]);
                assert_eq!(got[k].len(), want.len());
                for (g, w) in got[k].iter().zip(&want) {
                    // (The weights are in f32: a little room on both sides of a half.)
                    assert!((f64::from(*g) - w).abs() < most + 0.02, "{g}, not {w}");
                }
            }
        }
        // The same planes taken for bytes: other tables, though they lie alike.
        assert_eq!(shrink.areas.lock_ok().len(), 1);
        pic.desc = PictureDesc::of_planes(&sizes);
        let small = [(50, 21), (25, 21), (25, 21)];
        let out = shrink.run(&hand, &pic, &small).expect("shrunk");
        assert_eq!(out.desc.depth, Depth::Eight);
        assert_eq!(shrink.areas.lock_ok().len(), 2);
    }
}
