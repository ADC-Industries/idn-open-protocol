//! An input's filters on the GPU (spec/extensions/idn-switcher.md §S.17), run on the
//! compositor's device. A picture on that GPU already (a camera reconstructed there, a
//! source of this machine's) stays there: filtered from its buffer into another.
//!
//! One of 8 bits a sample comes out as the CPU filters it, to the bit; so does one that came
//! as SpeedHQ coefficients, reconstructed there as the compositor does. An alpha (a key's, a
//! mask's) stays there with it, as a fourth plane. On the CPU a 33-point LUT and a correction
//! on a 4K camera cost about two and a third cores, the reconstruction they forced included,
//! and a chroma key one and a half. Pictures that came as planes stay on the CPU (`worth_it`:
//! their way up and back cost more than the filters).
//!
//! One of 16 bits a sample stays there in 16: the same filters by the same tables, whose
//! values have their fractions (`gpu_filter16.wgsl`). So is one that has its 16 bits beside
//! its 8 ([`Frame::original`]) filtered from those, where both are the same values: the
//! filters are set on the program's. The CPU has no such filters: it takes such a picture, in
//! 8 bits, only where the GPU can't.
//!
//! What comes out says the colours of what went in ([`Frame::color`]).

use crate::filter::{Chain, GpuStep};
use crate::frame::{Frame, OnGpu, Samples};
use crate::gpu::{PictureUpload, Way, round4, write_planes};
use idn_common::backoff::Retry;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_open_protocol::color::{AlphaMode, ColorConfig, is_bt709};
use idn_open_protocol::gpu::{
    Bind, Buffers, GpuHandIn, GpuPicture, PlaneAt, PlaneJob, compute_pipeline, compute_pipelines,
    device_key, map_read, slot_layout,
};
use idn_open_protocol::picture::{Depth, PictureDesc};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

const GROUP: u32 = 64;

/// Runners a switcher has at most (each with its own buffers, sized to the largest
/// picture it filtered): as many inputs are filtered at once, others wait for one.
const RUNNERS: usize = 4;

/// One switcher's filter runners, once its compositor has a GPU ([`install`]), and whether
/// that failed (the CPU filters until it is tried again: [`Retry`]). Each switcher has its
/// own: one made after another in the process filters on its own device (they were the
/// process's: the first switcher's device was used and kept).
///
/// [`install`]: Self::install
#[derive(Default)]
pub struct GpuFilters {
    runners: Mutex<Runners>,
    /// A runner given back (or the runners installed or removed).
    back: Condvar,
    /// Since the first failure on this device.
    failed: Mutex<Option<Retry>>,
}

/// The runners: one input's filters each at a time. There was one, its lock held through
/// the GPU work and the read-back, so every input's filters waited on each other's (bug
/// run 2026-12).
#[derive(Default)]
struct Runners {
    /// Counted up at each install and remove: a runner of an earlier one isn't given back.
    era: u64,
    /// The installed runner, the one more are made from (`None`: none installed).
    model: Option<FilterGpu>,
    /// Runners not in use, and how many there are of this era (in use too).
    idle: Vec<FilterGpu>,
    made: usize,
}

/// A runner taken from the pool, given back when dropped (one a panic left is counted
/// out instead, so no one waits for it).
struct Taken<'a> {
    pool: &'a GpuFilters,
    era: u64,
    runner: Option<FilterGpu>,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let Some(f) = self.runner.take() else {
            return;
        };
        let mut r = self.pool.runners.lock_ok();
        if r.era == self.era {
            if std::thread::panicking() {
                r.made -= 1;
            } else {
                r.idle.push(f);
            }
        }
        drop(r);
        self.pool.back.notify_one();
    }
}

impl GpuFilters {
    /// Makes `f` the filter runner (the compositor's device; a compositor made again
    /// after a restart replaces it), unless `IDN_SWITCHER_FILTERS_CPU` is set.
    pub fn install(&self, f: FilterGpu) {
        if !idn_common::switches::on("IDN_SWITCHER_FILTERS_CPU") {
            self.set(Some(f));
        }
    }

    /// No runner (the compositor's GPU failed): filters on the CPU.
    pub fn remove(&self) {
        self.set(None);
    }

    fn set(&self, f: Option<FilterGpu>) {
        let mut r = self.runners.lock_ok();
        r.era += 1;
        // (A new device hasn't failed.)
        if f.is_some() {
            *self.failed.lock_ok() = None;
        }
        r.model = f;
        r.idle.clear();
        r.made = 0;
        drop(r);
        self.back.notify_all();
    }

    /// A runner of the one installed: an idle one, a new one while there are fewer than
    /// [`RUNNERS`], else the first given back. `None`: none installed.
    fn take(&self) -> Option<Taken<'_>> {
        let mut r = self.runners.lock_ok();
        loop {
            let pool = &mut *r;
            let model = pool.model.as_ref()?;
            let runner = match pool.idle.pop() {
                Some(f) => Some(f),
                None if pool.made < RUNNERS => {
                    pool.made += 1;
                    Some(model.sibling())
                }
                None => None,
            };
            if let Some(f) = runner {
                return Some(Taken {
                    pool: self,
                    era: pool.era,
                    runner: Some(f),
                });
            }
            r = self.back.wait_ok(r);
        }
    }

    /// Whether the GPU filters at `now`: it hasn't failed, or its wait is over (then it is
    /// tried again from this picture on).
    fn usable(&self, now: Instant) -> bool {
        let mut failed = self.failed.lock_ok();
        let Some(r) = failed.as_mut().filter(|r| r.off()) else {
            return true;
        };
        let again = r.due(now);
        if again {
            idn_open_protocol::log::log("switcher: input filters tried on the GPU again");
        }
        again
    }

    /// Whether a picture on the GPU, `width` wide, is filtered there now and stays there
    /// (else it would be read back, which whoever may not wait can't do).
    pub(crate) fn takes(&self, width: usize) -> bool {
        let made = self.runners.lock_ok().model.is_some();
        let off = self.failed.lock_ok().as_ref().is_some_and(|r| r.off());
        made && !off && width.is_multiple_of(8)
    }

    /// It failed: the CPU's until it is tried again. (One failing while it is off already
    /// was under way as it failed for another input.)
    fn gave_up(&self, why: &str, now: Instant) {
        let mut failed = self.failed.lock_ok();
        let r = failed.get_or_insert_with(Retry::of_gpu);
        if r.off() {
            return;
        }
        let next = match r.failed(now) {
            Some(w) => format!("the GPU tried again in {} s", w.as_secs_f64().round()),
            None => "from now on".to_owned(),
        };
        idn_open_protocol::log::log(&format!(
            "switcher: input filters on the CPU, {next} ({why})"
        ));
    }

    /// `f` through `chain` on the GPU at `t` seconds (for a scroll), if it runs there;
    /// `None`: on the CPU instead (no GPU, a picture better filtered here, or the GPU failed
    /// and isn't tried again yet). Keeps nothing of either.
    pub fn apply(&self, chain: &Chain, f: &Frame, t: f64) -> Option<Frame> {
        if chain.is_empty() || !worth_it(f) || !self.usable(Instant::now()) {
            return None;
        }
        let mut taken = self.take()?;
        let runner = taken.runner.as_mut().expect("taken with one");
        let size = (f.width, f.height);
        let deep = match sixteen(f) {
            Some(_) => runner.run16(&chain.gpu_steps16(size, t), f),
            None => Ok(None),
        };
        // (One whose 16 bits can't be filtered: the 8 beside them.)
        let refused = match &deep {
            Ok(made) => made.is_none(),
            Err(e) => e.starts_with(crate::TOO_LARGE),
        };
        let made = if refused && eight(f) {
            runner.run(&chain.gpu_steps(size, t), f).map(Some)
        } else {
            deep
        };
        match made {
            Ok(out) => out,
            // That picture alone on the CPU, the GPU kept for the others.
            Err(e) if e.starts_with(crate::TOO_LARGE) => None,
            Err(e) => {
                // (Its buffers may be part of it: new ones for the next picture.)
                runner.forget_buffers();
                // (Not one of a device replaced meanwhile.)
                let r = self.runners.lock_ok();
                if r.era == taken.era {
                    self.gave_up(&e, Instant::now());
                }
                drop(r);
                None
            }
        }
    }
}

/// `f`'s picture of 16-bit samples on the GPU, if its filters take one, and its colours: `f`
/// itself, or its original where its 8 bits are that one's rounded. (Where they were made
/// other colours, a key's colour or a correction set on them means something else on the
/// original's values.)
fn sixteen(f: &Frame) -> Option<(&OnGpu, ColorConfig)> {
    let deep = |g: &OnGpu| g.picture.desc.depth == Depth::Sixteen;
    if let Some(g) = f.gpu.as_deref().filter(|g| deep(g)) {
        return Some((g, f.color));
    }
    let o = f.original.as_deref()?;
    match &o.samples {
        Samples::OnGpu(g) if deep(g) && same_values(&o.color, &f.color) => Some((&**g, o.color)),
        _ => None,
    }
}

/// Whether samples in the colours `a` and `b` mean the same.
fn same_values(a: &ColorConfig, b: &ColorConfig) -> bool {
    // (The primaries of an SDR picture aren't looked at: it is taken as BT.709's.)
    (is_bt709(a) && is_bt709(b))
        || (a.matrix, a.limited, a.transfer, a.primaries)
            == (b.matrix, b.limited, b.transfer, b.primaries)
}

/// Whether the 8-bit filters take `f` on the GPU: it came as coefficients, or is there in 8
/// bits, in rows that can be copied as they are (`PictureUpload::add`: else it is read back
/// all the same).
fn eight(f: &Frame) -> bool {
    f.coefs.is_some()
        || f.gpu.as_ref().is_some_and(|g| {
            g.picture.desc.depth == Depth::Eight
                && matches!(g.picture.planes.len(), 3 | 4)
                && f.width.is_multiple_of(8)
        })
}

/// Whether `f` is filtered on the GPU: a picture that is there (it was read back for the
/// CPU's filters, and went up again to be drawn), and a camera's SpeedHQ coefficients,
/// reconstructed there (on the CPU the whole picture would be decoded first: a sharpen on
/// a 4K camera 53% of a core there, 62% here). A picture that came as planes stays here,
/// its way up and back costing more than any filter (a 4K60 file on a 2160p30 program: a
/// LUT 109% against 86%, a correction and a sharpen 160% against 125% recorded). (One of 16
/// bits is read where it lies, and would lose them here.)
fn worth_it(f: &Frame) -> bool {
    f.width > 0 && f.height > 0 && (sixteen(f).is_some() || eight(f))
}

/// How far into its buffer the planes of `pic` reach, a 16-bit picture of `w` × `h` the
/// filters can read as it lies: Y, Cb and Cr of half the width (4:2:2 or 4:2:0), alpha if it
/// has one. `None`: laid out otherwise.
fn reach16(pic: &GpuPicture, w: usize, h: usize) -> Option<u64> {
    let [y, cb, cr, alpha @ ..] = &pic.planes[..] else {
        return None;
    };
    let is = |p: &PlaneAt, w: usize, h: usize| (p.width as usize, p.height as usize) == (w, h);
    let (cw, ch) = (Frame::chroma_width(w), cb.height as usize);
    let shaped = is(y, w, h)
        && is(cb, cw, ch)
        && is(cr, cw, ch)
        && (ch == h || ch == h.div_ceil(2))
        && alpha.len() <= 1
        && alpha.iter().all(|a| is(a, w, h));
    // (Each sample whole in one word.)
    let lies = pic.planes.iter().all(|p| {
        p.offset.is_multiple_of(2) && p.row_bytes.is_multiple_of(2) && p.row_bytes >= 2 * p.width
    });
    let end = pic
        .planes
        .iter()
        .map(|p| p.offset + u64::from(p.row_bytes) * u64::from(p.height))
        .max()?
        .next_multiple_of(4);
    (shaped && lies && end <= pic.buffer.size() && end <= u64::from(u32::MAX)).then_some(end)
}

/// Buffers of filtered pictures a runner keeps for the next ones (those shown and held
/// meanwhile are in use).
const KEPT: usize = 4;

/// Tables on the device, each with the chain's table it was made from.
type TablesUp = Vec<(Arc<Vec<u32>>, wgpu::Buffer)>;

/// A step's parameters at most, in bytes (the 16-bit shader's; the other takes 64).
const PARAMS: u64 = 112;

/// The filter pipelines and their buffers on the compositor's device.
pub struct FilterGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    /// The one for 16-bit pictures (it binds the same), made when the first one comes; one
    /// for a runner and the others made from it.
    pipeline16: Arc<OnceLock<wgpu::ComputePipeline>>,
    layout: wgpu::BindGroupLayout,
    /// The picture's way up (coefficients reconstructed there).
    ways: PictureUpload,
    /// Two picture buffers (a step reads one, writes the other) and the read-back copy,
    /// with their size in bytes.
    bufs: Option<(wgpu::Buffer, wgpu::Buffer, wgpu::Buffer, u64)>,
    /// A 16-bit picture between two steps: one such buffer for two steps, two for more.
    between: Vec<wgpu::Buffer>,
    /// The filtered pictures that stay on the GPU, each its own until nothing shows it.
    out: Buffers,
    /// Tables up, by the address of the chain's table (a chain keeps its tables); one
    /// list for a runner and the others made from it, each table up once.
    tables: Arc<Mutex<TablesUp>>,
    /// Each step's parameters (a uniform buffer a step, kept).
    params: Vec<wgpu::Buffer>,
    errors: Arc<Mutex<Option<String>>>,
}

/// No filtered pictures yet.
fn outputs() -> Buffers {
    use wgpu::BufferUsages as U;
    Buffers::new("filtered", U::STORAGE | U::COPY_SRC | U::COPY_DST, KEPT)
}

impl FilterGpu {
    pub(crate) fn new(
        GpuHandIn { device, queue }: GpuHandIn,
        ways: PictureUpload,
        errors: Arc<Mutex<Option<String>>>,
    ) -> FilterGpu {
        let (pipeline, layout) = compute_pipeline(
            &device,
            "filters",
            include_str!("gpu_filter.wgsl"),
            &[Bind::Uniform, Bind::Read, Bind::Write, Bind::Read],
        );
        FilterGpu {
            device,
            queue,
            pipeline,
            pipeline16: Arc::default(),
            layout,
            ways,
            bufs: None,
            between: Vec::new(),
            out: outputs(),
            tables: Arc::default(),
            params: Vec::new(),
            errors,
        }
    }

    /// Another runner on this one's device and pipelines, with buffers of its own.
    fn sibling(&self) -> FilterGpu {
        FilterGpu {
            device: self.device.clone(),
            queue: self.queue.clone(),
            pipeline: self.pipeline.clone(),
            pipeline16: self.pipeline16.clone(),
            layout: self.layout.clone(),
            ways: self.ways.sibling(),
            bufs: None,
            between: Vec::new(),
            out: outputs(),
            tables: self.tables.clone(),
            params: Vec::new(),
            errors: self.errors.clone(),
        }
    }

    /// Its picture buffers let go: new ones for the next picture.
    fn forget_buffers(&mut self) {
        self.bufs = None;
        self.between.clear();
        self.out = outputs();
    }

    fn table(&self, t: &Arc<Vec<u32>>) -> wgpu::Buffer {
        let mut tables = self.tables.lock_ok();
        if let Some((_, b)) = tables.iter().find(|(k, _)| Arc::ptr_eq(k, t)) {
            return b.clone();
        }
        let b = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("filter table"),
            size: (t.len().max(1) * 4) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.queue.write_buffer(&b, 0, bytemuck::cast_slice(t));
        // The tables of chains no longer used go (a LUT's is 4 MB).
        tables.retain(|(k, _)| Arc::strong_count(k) > 1);
        tables.push((t.clone(), b.clone()));
        b
    }

    /// Each step's parameters into a buffer of its own, kept and written again each
    /// picture, not a new one each step of each picture.
    fn write_params<const N: usize>(&mut self, params: &[[u32; N]]) {
        while self.params.len() < params.len() {
            self.params
                .push(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("filter params"),
                    size: PARAMS,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
        }
        for (buf, p) in self.params.iter().zip(params) {
            self.queue.write_buffer(buf, 0, bytemuck::cast_slice(p));
        }
    }

    /// Records one step: its parameters, the picture `from`, where it goes, its table, over
    /// `groups` of `pipeline`'s workgroups.
    fn step(
        &self,
        enc: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        binds: [wgpu::BindingResource<'_>; 4],
        groups: (u32, u32),
    ) {
        let mut binding = 0;
        let entries = binds.map(|resource| {
            binding += 1;
            wgpu::BindGroupEntry {
                binding: binding - 1,
                resource,
            }
        });
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("filters"),
            layout: &self.layout,
            entries: &entries,
        });
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("filter"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(groups.0, groups.1, 1);
    }

    /// This device as a picture made on it is handed on.
    fn hand(&self) -> GpuHandIn {
        GpuHandIn {
            device: self.device.clone(),
            queue: self.queue.clone(),
        }
    }

    /// Whether `d` is this runner's device.
    fn is_on(&self, d: &wgpu::Device) -> bool {
        match (device_key(d), device_key(&self.device)) {
            (Some(a), Some(b)) => a == b,
            _ => *d == self.device,
        }
    }

    /// The picture `f`, of 16-bit samples on this GPU ([`sixteen`]), through `steps`
    /// ([`Chain::gpu_steps16`]): another such picture there, 4:2:2, with alpha where it had
    /// one or a step gives it one; its bits and colours as they were. Nothing is read back,
    /// and nothing is beside it: what takes 8 bits rounds them there. `None`: not one it can
    /// read (on another device, or laid out in another way).
    pub(crate) fn run16(&mut self, steps: &[GpuStep], f: &Frame) -> Result<Option<Frame>, String> {
        let (w, h) = (f.width, f.height);
        let Some((g, color)) = sixteen(f).filter(|(g, _)| self.is_on(&g.hand.device)) else {
            return Ok(None);
        };
        let Some(end) = reach16(&g.picture, w, h) else {
            return Ok(None);
        };
        if steps.is_empty() {
            return Err("no filters".into());
        }
        let cw = Frame::chroma_width(w);
        let had_alpha = g.picture.planes.len() > 3 && f.a.is_some();
        let alpha = had_alpha || steps.iter().any(GpuStep::gives_alpha);
        // What is written: in the slots' layout, between two steps always with room for
        // alpha (the planes before it lie the same).
        let sizes = [w, cw, cw, w].map(|w| (w as u32, h as u32));
        let (all, most) = slot_layout(&sizes, Depth::Sixteen);
        let (to, bytes) = slot_layout(&sizes[..if alpha { 4 } else { 3 }], Depth::Sixteen);
        let limits = self.device.limits();
        let limit = (limits.max_storage_buffer_binding_size).min(limits.max_buffer_size);
        if most.max(end) > limit {
            return Err(format!(
                "{}a 16-bit picture of {w}x{h} to filter",
                crate::TOO_LARGE
            ));
        }
        self.between.retain(|b| b.size() >= most);
        while self.between.len() < (steps.len() - 1).min(2) {
            self.between
                .push(self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("filter 16 bits"),
                    size: most,
                    usage: wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                }));
        }
        let out = self.out.get(&self.device, bytes);
        // Offsets and rows as the shader has them (no alpha: unused).
        let offs = |p: &[PlaneAt]| -> [u32; 4] {
            std::array::from_fn(|k| p.get(k).map_or(0, |p| p.offset as u32))
        };
        let rows = |p: &[PlaneAt]| -> [u32; 4] {
            std::array::from_fn(|k| p.get(k).map_or(0, |p| p.row_bytes))
        };
        let mut has = had_alpha;
        let params: Vec<[u32; 28]> = steps
            .iter()
            .enumerate()
            .map(|(k, s)| {
                // As `Params` in the shader.
                let from = if k == 0 { &g.picture.planes } else { &all };
                let had = has;
                has |= s.gives_alpha();
                let vecs: [[u32; 4]; 7] = [
                    offs(from),
                    rows(from),
                    offs(&all),
                    rows(&all),
                    [w as u32, h as u32, cw as u32, from[1].height],
                    [s.op, had as u32, has as u32, s.opacity],
                    [s.shift[0], s.shift[1], 0, 0],
                ];
                std::array::from_fn(|i| vecs[i / 4][i % 4])
            })
            .collect();
        self.write_params(&params);
        let tables: Vec<wgpu::Buffer> = steps.iter().map(|s| self.table(&s.table)).collect();
        let pipeline = self.pipeline16.get_or_init(|| {
            let source = include_str!("gpu_filter16.wgsl");
            let [p] = compute_pipelines(&self.device, "filters 16", source, &self.layout, ["main"]);
            p
        });
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("filters 16"),
            });
        // (Eight by eight invocations to a group, four pixels to one.)
        let groups = (w.div_ceil(32) as u32, h.div_ceil(8) as u32);
        for (k, (p, t)) in self.params.iter().zip(&tables).enumerate() {
            let from = match k {
                0 => wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &g.picture.buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(end),
                }),
                k => self.between[(k - 1) % 2].as_entire_binding(),
            };
            let to = if k + 1 == steps.len() {
                &*out
            } else {
                &self.between[k % 2]
            };
            let binds = [
                p.as_entire_binding(),
                from,
                to.as_entire_binding(),
                t.as_entire_binding(),
            ];
            self.step(&mut enc, pipeline, binds, groups);
        }
        self.queue.submit([enc.finish()]);
        if let Some(e) = self.errors.lock_ok().clone() {
            return Err(format!("GPU: {e}"));
        }
        let mut desc = PictureDesc {
            layout: if alpha { Fourcc::Shq7 } else { Fourcc::Shq2 },
            color,
            ..g.picture.desc
        };
        if !had_alpha {
            // (A key's: the colour is left as it is.)
            desc.color.wire_alpha = AlphaMode::Straight;
        }
        let picture = GpuPicture::new(out, to, desc);
        Ok(Some(Frame::on_gpu(picture, self.hand(), g.reads.clone())))
    }

    /// The picture `f` through `steps` ([`Chain::gpu_steps`]), in 8 bits as the CPU does it,
    /// in the colours it has. One that is on the GPU, or came as coefficients, stays there,
    /// its alpha a fourth plane; another is read back.
    pub(crate) fn run(&mut self, steps: &[GpuStep], f: &Frame) -> Result<Frame, String> {
        let (w, h) = (f.width, f.height);
        let cw = Frame::chroma_width(w);
        if w == 0 || h == 0 || steps.is_empty() {
            return Err("an empty picture".into());
        }
        let (ly, lc) = (round4(w * h), round4(cw * h));
        let off = [0, ly, ly + lc, ly + 2 * lc];
        let size = (ly + 2 * lc + ly) as u64;
        if self.bufs.as_ref().is_none_or(|b| b.3 < size) {
            use wgpu::BufferUsages as U;
            let mk = |label, size: u64, usage| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage,
                    mapped_at_creation: false,
                })
            };
            let size = size * 5 / 4 / 4 * 4 + 4;
            self.bufs = Some((
                mk("filter a", size, U::STORAGE | U::COPY_SRC | U::COPY_DST),
                mk("filter b", size, U::STORAGE | U::COPY_SRC | U::COPY_DST),
                mk("filter read back", size, U::MAP_READ | U::COPY_DST),
                size,
            ));
        }
        let tables: Vec<wgpu::Buffer> = steps.iter().map(|s| self.table(&s.table)).collect();
        let (a, ..) = self.bufs.as_ref().expect("made above");
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("filters"),
            });
        // A picture that came as coefficients is made there, else its planes go up.
        self.ways.clear();
        let way = self.ways.add(f, 0, (off, size as usize), false);
        if let Way::Planes(read) = &way {
            write_planes(&self.queue, a, 0, off, read.as_deref().unwrap_or(f));
        }
        self.ways.record(&mut enc, a)?;
        // (The picture isn't held until the next one.)
        self.ways.clear();
        // A coefficient picture carries its alpha in the coefficients (its `a` is an empty
        // placeholder): it has alpha when its FourCC says (keyed graphics came out opaque
        // when filtered on the GPU). So one on the GPU, by its planes.
        let there = f.gpu.as_ref().filter(|_| f.a.is_some());
        let mut had_alpha = there.is_some_and(|g| g.picture.planes.len() > 3)
            || f.a.as_ref().is_some_and(|a| !a.is_empty())
            || f.coefs.as_ref().is_some_and(|c| c.fourcc.has_alpha());
        let (ny, nc) = ((w * h).div_ceil(4) as u32, (cw * h).div_ceil(4) as u32);
        let groups = (2 * ny + 2 * nc).div_ceil(GROUP);
        let params: Vec<[u32; 16]> = steps
            .iter()
            .map(|s| {
                // As `Params` in the shader.
                let p: [u32; 16] = [
                    s.op,
                    w as u32,
                    h as u32,
                    cw as u32,
                    off[0] as u32,
                    off[1] as u32,
                    off[2] as u32,
                    off[3] as u32,
                    ny,
                    nc,
                    ny,
                    had_alpha as u32,
                    s.opacity,
                    s.shift[0],
                    s.shift[1],
                    0,
                ];
                had_alpha |= s.gives_alpha();
                p
            })
            .collect();
        self.write_params(&params);
        let (a, b, back, _) = self.bufs.as_ref().expect("made above");
        let groups = (groups.min(65535), groups.div_ceil(65535));
        for (k, (p, t)) in self.params.iter().zip(&tables).enumerate() {
            let (from, to) = if k % 2 == 0 { (a, b) } else { (b, a) };
            let binds = [p, from, to, t].map(|b| b.as_entire_binding());
            self.step(&mut enc, &self.pipeline, binds, groups);
        }
        let last = if steps.len() % 2 == 1 { b } else { a };
        // From the GPU (or made there), and nothing of it needed here: it stays there, in a
        // buffer of its own. (Rows of whole words.)
        let stays =
            (f.gpu.is_some() || f.coefs.is_some()) && w.is_multiple_of(4) && cw.is_multiple_of(4);
        if stays {
            let sizes = [w, cw, cw, w].map(|w| (w as u32, h as u32));
            let sizes = &sizes[..if had_alpha { 4 } else { 3 }];
            let (to, bytes) = slot_layout(sizes, Depth::Eight);
            let jobs: Vec<PlaneJob> = to
                .iter()
                .zip(off)
                .map(|(&to, at)| PlaneJob {
                    from: PlaneAt {
                        offset: at as u64,
                        row_bytes: to.width,
                        ..to
                    },
                    to,
                    double_rows: false,
                })
                .collect();
            let buffer = self.out.get(&self.device, bytes);
            self.ways.copy_planes(&mut enc, last, &buffer, &jobs)?;
            self.queue.submit([enc.finish()]);
            if let Some(e) = self.errors.lock_ok().clone() {
                return Err(format!("GPU: {e}"));
            }
            let reads = f.gpu.as_ref().map(|g| g.reads.clone()).unwrap_or_default();
            let picture = GpuPicture::eight(buffer, to).with_color(f.color);
            return Ok(Frame::on_gpu(picture, self.hand(), reads));
        }
        enc.copy_buffer_to_buffer(last, 0, back, 0, size);
        let submission = self.queue.submit([enc.finish()]);
        map_read(&self.device, back.slice(..size), submission)
            .map_err(|e| format!("GPU: a filtered picture could not be read back ({e})"))?;
        if let Some(e) = self.errors.lock_ok().clone() {
            back.unmap();
            return Err(format!("GPU: {e}"));
        }
        let out = {
            let data = back
                .slice(..size)
                .get_mapped_range()
                .map_err(|e| format!("GPU: {e}"))?;
            let plane = |k: usize, n: usize| {
                let mut v = Plane::buffer(n);
                idn_open_protocol::mem::copy_uncached(&mut v, &data[off[k]..off[k] + n]);
                v
            };
            let (y, cb, cr) = (plane(0, w * h), plane(1, cw * h), plane(2, cw * h));
            let mut made = Frame::from_planes(w, h, crate::frame::Sampling::S422, y, cb, cr);
            made.a = had_alpha.then(|| plane(3, w * h));
            made.color = f.color;
            made
        };
        back.unmap();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{Chain, items_from_json};
    use idn_open_protocol::color::{Matrix, Primaries, Transfer};
    use idn_open_protocol::gpu::ReadBuffers;
    use serde_json::json;

    /// The filters `v`, a mask's picture whatever its file is called.
    fn chain(v: serde_json::Value) -> Chain {
        let load = |_: &str| Ok(crate::frame::varied(40, 20, 3, false));
        Chain::new(items_from_json(&v).unwrap(), Some(&load)).unwrap()
    }

    /// An HDR source's colours.
    fn pq() -> ColorConfig {
        ColorConfig {
            matrix: Matrix::Bt2020,
            transfer: Transfer::Pq,
            primaries: Primaries::Bt2020,
            ..Default::default()
        }
    }

    /// The moment the filters are run at: a scroll has come some way.
    const AT: f64 = 1.37;

    /// The switcher's GPU for a test; `None`, said so, without one.
    fn gpu() -> Option<crate::gpu::Gpu> {
        match crate::gpu::Gpu::new(64, 64) {
            Ok(g) => Some(g),
            Err(e) => {
                idn_common::testing::skip("gpu", e);
                None
            }
        }
    }

    /// A picture with every value in it: odd width, colour everywhere, and alpha.
    fn picture(w: usize, h: usize, alpha: bool) -> Frame {
        let mut s = 0x9e37_79b9u32;
        let mut next = move |lo: u32, hi: u32| {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            (lo + s % (hi - lo + 1)) as u8
        };
        let cw = Frame::chroma_width(w);
        let y = (0..w * h).map(|_| next(16, 235)).collect();
        let cb = (0..cw * h).map(|_| next(16, 240)).collect();
        let cr = (0..cw * h).map(|_| next(16, 240)).collect();
        let mut f = Frame::from_planes(w, h, crate::frame::Sampling::S422, y, cb, cr);
        f.a = alpha.then(|| (0..w * h).map(|_| next(0, 255)).collect());
        f
    }

    /// `f` (4:2:2), with its alpha if it has one, as a picture on `fg`'s GPU.
    fn on_the_gpu(fg: &FilterGpu, f: &Frame) -> Frame {
        let cw = Frame::chroma_width(f.width);
        let sizes = [f.width, cw, cw, f.width].map(|w| (w as u32, f.height as u32));
        let sizes = &sizes[..if f.a.is_some() { 4 } else { 3 }];
        let (planes, bytes) = slot_layout(sizes, Depth::Eight);
        let mut data = vec![0u8; bytes as usize];
        let alpha = f.a.as_deref().unwrap_or_default();
        for (p, from) in planes.iter().zip([f.y(), f.cb(), f.cr(), alpha]) {
            for (y, row) in from.chunks_exact(p.width as usize).enumerate() {
                let at = p.offset as usize + y * p.row_bytes as usize;
                data[at..at + row.len()].copy_from_slice(row);
            }
        }
        let buffer = outputs().get(&fg.device, bytes);
        fg.queue.write_buffer(&buffer, 0, &data);
        let hand = GpuHandIn {
            device: fg.device.clone(),
            queue: fg.queue.clone(),
        };
        Frame::on_gpu(GpuPicture::eight(buffer, planes), hand, Arc::default())
    }

    /// Samples of 16 bits as a picture on `fg`'s GPU: 4:2:2, or 4:2:0 by the rows of its
    /// chroma, with alpha as a fourth plane; `bits` of them meant.
    fn sixteen_on_the_gpu(
        fg: &FilterGpu,
        (w, h): (usize, usize),
        samples: &[Vec<u16>],
        (bits, color): (u8, ColorConfig),
    ) -> Frame {
        let cw = Frame::chroma_width(w);
        let layout = match (samples.len(), samples[1].len() == cw * h) {
            (4, _) => Fourcc::Shq7,
            (_, true) => Fourcc::Shq2,
            _ => Fourcc::Shq0,
        };
        let desc = PictureDesc::sixteen(layout, w as u32, h as u32, bits).with_color(color);
        let (planes, bytes) = slot_layout(&desc.plane_sizes(), Depth::Sixteen);
        let mut data = vec![0u8; bytes as usize];
        for (p, from) in planes.iter().zip(samples) {
            assert_eq!(from.len(), (p.width * p.height) as usize);
            for (k, v) in from.iter().enumerate() {
                let (x, y) = (k % p.width as usize, k / p.width as usize);
                let at = p.offset as usize + y * p.row_bytes as usize + 2 * x;
                data[at..at + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
        let buffer = outputs().get(&fg.device, bytes);
        fg.queue.write_buffer(&buffer, 0, &data);
        Frame::on_gpu(
            GpuPicture::new(buffer, planes, desc),
            fg.hand(),
            Arc::default(),
        )
    }

    /// The 16-bit samples of a picture that is on the GPU.
    fn read16(f: &Frame) -> Vec<Vec<u16>> {
        let (g, _) = sixteen(f).expect("16 bits on the GPU");
        g.picture
            .read_planes16_kept(&g.hand, &ReadBuffers::default())
            .expect("read back")
    }

    /// `f`'s planes in 16 bits, its alpha last if it has one.
    fn widened(f: &Frame) -> Vec<Vec<u16>> {
        let alpha = f.a.as_deref();
        [Some(f.y()), Some(f.cb()), Some(f.cr()), alpha]
            .into_iter()
            .flatten()
            .map(|p| p.iter().map(|&v| u16::from(v) << 8).collect())
            .collect()
    }

    /// The largest difference between two pictures' samples, in 8-bit levels.
    fn apart(a: &[Vec<u16>], b: &[Vec<u16>]) -> f64 {
        assert_eq!(a.len(), b.len(), "planes");
        let mut most = 0;
        for (p, q) in a.iter().zip(b) {
            assert_eq!(p.len(), q.len(), "samples");
            let d = p.iter().zip(q).map(|(x, y)| x.abs_diff(*y)).max();
            most = most.max(d.unwrap_or(0));
        }
        f64::from(most) / 256.0
    }

    /// A 17-point LUT that bends every colour (not the identity).
    fn cube(dir: &std::path::Path) -> String {
        let mut t = String::from("LUT_3D_SIZE 17\n");
        for b in 0..17 {
            for g in 0..17 {
                for r in 0..17 {
                    let (r, g, b) = (r as f32 / 16.0, g as f32 / 16.0, b as f32 / 16.0);
                    t += &format!("{} {} {}\n", r.powf(0.8), (g * 0.9 + b * 0.1), b * b);
                }
            }
        }
        let f = dir.join("bend.cube");
        std::fs::write(&f, t).unwrap();
        f.to_string_lossy().into_owned()
    }

    /// A failure leaves the filters to the CPU until its wait is over; the next is waited
    /// for longer, and a new device hasn't failed.
    #[test]
    fn after_a_failure_the_gpu_is_tried_again() {
        use std::time::Duration;
        let s = Duration::from_secs;
        let pool = GpuFilters::default();
        *pool.failed.lock_ok() = Some(Retry::new(s(10), s(600)));
        let mut now = Instant::now();
        assert!(pool.usable(now));
        for wait in [10, 20] {
            pool.gave_up("lost", now);
            // (Another input's, under way as it failed: not counted again.)
            pool.gave_up("lost", now);
            assert!(!pool.usable(now + s(wait - 1)));
            now += s(wait);
            assert!(pool.usable(now) && pool.usable(now));
        }
        *pool.failed.lock_ok() = None;
        assert!(pool.usable(now));
    }

    /// Every filter, alone and chained, gives on the GPU exactly what it gives on the CPU:
    /// odd and even widths, with and without alpha. Skipped without a GPU.
    #[test]
    fn the_gpu_filters_as_the_cpu_does() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(gpu) = gpu() else { return };
        let mut fg = gpu.filter_gpu();
        let dir = idn_common::testing::TempDir::new("idn-gpu-filter");
        let lut = cube(&dir);
        let chains = [
            json!([{"type": "correct", "gamma": 1.3, "contrast": 0.2, "hue": 25, "saturation": 1.4}]),
            json!([{"type": "correct", "brightness": -0.1, "opacity": 0.6}]),
            json!([{"type": "lut", "file": lut, "amount": 0.8}]),
            json!([{"type": "chroma_key", "colour": "#00c800", "similarity": 0.35}]),
            json!([{"type": "colour_key", "colour": "#3060a0", "similarity": 0.3, "smoothness": 0.1}]),
            json!([{"type": "luma_key", "min": 0.2, "min_smooth": 0.1, "max": 0.9}]),
            json!([{"type": "correct", "gamma": 0.9}, {"type": "lut", "file": lut},
                   {"type": "chroma_key"}, {"type": "luma_key", "min": 0.1}]),
            json!([{"type": "correct", "gamma": 1.0}, {"type": "sharpen", "amount": 0.7}]),
            json!([{"type": "luma_key", "min": 0.05}, {"type": "sharpen", "amount": 0.0}]),
            json!([{"type": "correct", "gamma": 1.2}, {"type": "sharpen", "amount": 1.0},
                   {"type": "chroma_key"}]),
            json!([{"type": "mask", "file": "m.png"}]),
            json!([{"type": "luma_key", "min": 0.3, "min_smooth": 0.2},
                   {"type": "mask", "file": "m.png", "invert": true}]),
            json!([{"type": "scroll", "x": 0.3, "y": -0.2}]),
            json!([{"type": "chroma_key"}, {"type": "scroll", "x": -0.4, "y": 0.6},
                   {"type": "sharpen"}]),
        ];
        for v in chains {
            let c = chain(v.clone());
            for (w, h, alpha) in [(37, 9, false), (64, 16, true), (1, 3, false), (33, 2, true)] {
                let pic = picture(w, h, alpha);
                let want = c.apply(&pic, AT);
                let got = fg.run(&c.gpu_steps((w, h), AT), &pic).unwrap();
                assert!(got.y() == want.y(), "{v} {w}x{h}: luma");
                assert!(
                    got.cb() == want.cb() && got.cr() == want.cr(),
                    "{v} {w}x{h}: chroma"
                );
                assert_eq!(got.a, want.a, "{v} {w}x{h}: alpha");
            }
        }
        // A camera's SpeedHQ coefficients: reconstructed on the GPU, then filtered (f64:
        // to the bit; f32: a step off now and then).
        use idn_open_protocol::shq::encode::{EncodeInput, EncodeOptions, encode};
        use idn_open_protocol::shq::{Fourcc, Limits, VideoParams, decode_coefficients};
        let src = picture(96, 32, false);
        let planes = [
            Plane {
                width: 96,
                height: 32,
                data: src.y().to_vec(),
            },
            Plane {
                width: 48,
                height: 32,
                data: src.cb().to_vec(),
            },
            Plane {
                width: 48,
                height: 32,
                data: src.cr().to_vec(),
            },
        ];
        let payload = encode(
            &EncodeInput {
                fourcc: Fourcc::Shq2,
                width: 96,
                height: 32,
                planes: &planes,
                precise: None,
            },
            &EncodeOptions {
                quality: 90,
                ..Default::default()
            },
        );
        let vp = VideoParams {
            fourcc: *b"SHQ2",
            width: 96,
            height: 32,
            field_id: 0,
        };
        let coefs = decode_coefficients(&vp, &payload, &Limits::default()).unwrap();
        let s422 = crate::frame::Sampling::S422;
        let mut cam = Frame::from_planes(96, 32, s422, Vec::new(), Vec::new(), Vec::new());
        cam.coefs = Some(Arc::new(coefs));
        let exact = gpu.precision() == crate::idct::Precision::F64;
        for v in [
            json!([{"type": "lut", "file": lut}]),
            json!([{"type": "chroma_key"}]),
        ] {
            let c = chain(v.clone());
            let want = c.apply(&cam, AT);
            let got = fg.run(&c.gpu_steps((96, 32), AT), &cam).unwrap();
            assert!(got.gpu.is_some(), "{v}: left there");
            let got = got.pixels();
            assert_eq!(got.a.is_some(), want.a.is_some(), "{v}");
            let off = |a: &[u8], b: &[u8]| a.iter().zip(b).filter(|(x, y)| x != y).count();
            let n = off(got.y(), want.y()) + off(got.cb(), want.cb()) + off(got.cr(), want.cr());
            assert!(
                if exact {
                    n == 0
                } else {
                    n * 100 < got.y().len()
                },
                "{v}: {n} samples differ"
            );
        }
        // A picture on the GPU: it stays there, filtered as here, with its own alpha or a
        // key's.
        for (v, alpha) in [
            (json!([{"type": "correct", "gamma": 1.2}]), false),
            (
                json!([{"type": "lut", "file": lut}, {"type": "sharpen"}]),
                false,
            ),
            (json!([{"type": "scroll", "x": 0.2, "y": 0.4}]), false),
            (json!([{"type": "sharpen"}, {"type": "chroma_key"}]), false),
            (json!([{"type": "mask", "file": "m.png"}]), false),
            (json!([{"type": "correct", "gamma": 1.2}]), true),
        ] {
            let c = chain(v.clone());
            let pic = picture(64, 16, alpha);
            let there = on_the_gpu(&fg, &pic);
            assert!(worth_it(&there));
            let want = c.apply(&pic, AT);
            let got = fg.run(&c.gpu_steps((64, 16), AT), &there).unwrap();
            assert!(got.gpu.is_some(), "{v}: left there");
            assert_eq!(got.a.is_some(), want.a.is_some(), "{v}");
            let got = got.pixels();
            assert!(got.y() == want.y(), "{v}: luma");
            assert!(
                got.cb() == want.cb() && got.cr() == want.cr(),
                "{v}: chroma"
            );
            assert_eq!(got.a, want.a, "{v}: alpha");
        }
        // Coefficients come up; planes don't.
        assert!(!worth_it(&picture(64, 16, false)));
        assert!(worth_it(&cam) && !worth_it(&Frame::empty()));
        let lut = chain(json!([{"type": "lut", "file": cube(&dir)}]));
        // Inputs filtered at once, each on a runner of its own (at most `RUNNERS`): each
        // picture as one runner alone gives it, every runner given back.
        if idn_common::switches::on("IDN_SWITCHER_FILTERS_CPU") {
            idn_common::testing::skip("host", "IDN_SWITCHER_FILTERS_CPU is set");
            return;
        }
        let pool = GpuFilters::default();
        pool.install(gpu.filter_gpu());
        let alone = fg.run(&lut.gpu_steps((96, 32), AT), &cam).unwrap();
        let alone = alone.pixels();
        std::thread::scope(|s| {
            for _ in 0..2 * RUNNERS {
                s.spawn(|| {
                    for _ in 0..3 {
                        let got = pool.apply(&lut, &cam, AT).expect("filtered there");
                        assert!(got.pixels() == alone);
                    }
                });
            }
        });
        let r = pool.runners.lock_ok();
        assert!((1..=RUNNERS).contains(&r.made) && r.idle.len() == r.made);
        // One table up for them all.
        assert_eq!(r.model.as_ref().unwrap().tables.lock_ok().len(), 1);
    }

    /// A 16-bit picture stays on the GPU in 16 bits through every filter. One whose samples
    /// are 8-bit levels comes out as the CPU makes it in 8 bits, within what that rounds:
    /// every size, in 4:2:2 and 4:2:0, with and without alpha.
    #[test]
    fn a_16_bit_picture_is_filtered_as_the_8_bit_one() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(gpu) = gpu() else { return };
        let mut fg = gpu.filter_gpu();
        // Each with how far apart the two may be: a half for each time the 8-bit way rounds
        // (more where a sharpen follows and takes that further).
        let chains = [
            (
                json!([{"type": "correct", "gamma": 1.3, "contrast": 0.2, "hue": 25}]),
                0.51,
            ),
            (json!([{"type": "correct", "opacity": 0.6}]), 0.51),
            (
                json!([{"type": "chroma_key", "similarity": 0.35, "smoothness": 0.3}]),
                1.6,
            ),
            (
                json!([{"type": "luma_key", "min": 0.2, "min_smooth": 0.3}]),
                1.1,
            ),
            (json!([{"type": "sharpen", "amount": 0.7}]), 1.8),
            (json!([{"type": "mask", "file": "m.png"}]), 0.51),
            (
                json!([{"type": "mask", "file": "m.png", "invert": true}]),
                0.51,
            ),
            (json!([{"type": "scroll", "x": 0.3, "y": -0.2}]), 0.0),
            (
                json!([{"type": "scroll", "x": 0.3}, {"type": "mask", "file": "m.png"},
                       {"type": "scroll", "y": 0.7}, {"type": "correct", "opacity": 0.5}]),
                1.1,
            ),
        ];
        for (v, within) in chains {
            let c = chain(v.clone());
            for (w, h, alpha, half) in [
                (64, 16, false, false),
                (64, 16, true, false),
                (37, 9, true, false),
                (33, 5, false, true),
                (130, 6, false, true),
                (1, 3, false, false),
            ] {
                let mut pic = picture(w, h, alpha);
                if half {
                    pic = pic.into_420();
                }
                let usual = (8, ColorConfig::default());
                let there = sixteen_on_the_gpu(&fg, (w, h), &widened(&pic), usual);
                assert!(worth_it(&there));
                let steps = c.gpu_steps16((w, h), AT);
                let got = fg.run16(&steps, &there).unwrap().expect("filtered there");
                // (As the CPU filters a 4:2:0 picture of the GPU's: read back as 4:2:2.)
                let want = c.apply(&pic.into_422(), AT);
                assert_eq!((got.width, got.height), (w, h));
                assert_eq!(got.a.is_some(), want.a.is_some(), "{v} {w}x{h}");
                let d = apart(&read16(&got), &widened(&want));
                assert!(d <= within, "{v} {w}x{h}: {d} levels apart");
                // What takes it in 8 bits gets its alpha too.
                let read = got.pixels();
                assert_eq!(read.a.is_some(), want.a.is_some(), "{v} {w}x{h}");
                assert!(read.y().len() == w * h && read.cb().len() == want.cb().len());
            }
        }
    }

    /// The steps between 8-bit levels go through: a 10-bit ramp corrected is the correction
    /// of each of its values, and through a LUT that changes nothing it is the ramp; its
    /// bits and colours stay with it.
    #[test]
    fn ten_bits_keep_their_steps() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(gpu) = gpu() else { return };
        let mut fg = gpu.filter_gpu();
        let dir = idn_common::testing::TempDir::new("idn-gpu-filter-16");
        let mut same = String::from("LUT_3D_SIZE 2\n");
        for i in 0..8 {
            same += &format!("{} {} {}\n", i & 1, i >> 1 & 1, i >> 2);
        }
        let file = dir.join("same.cube");
        std::fs::write(&file, same).unwrap();
        // Greys from 160 to 860 (of 1023), with a little colour that changes slowly.
        let (w, h) = (700, 2);
        let cw = Frame::chroma_width(w);
        let ramp = |n: usize, f: &dyn Fn(usize) -> usize| -> Vec<u16> {
            (0..n * h).map(|i| (f(i % n) << 6) as u16).collect()
        };
        let samples = vec![
            ramp(w, &|x| 160 + x),
            ramp(cw, &|c| 500 + c / 20),
            ramp(cw, &|c| 520 - c / 20),
        ];
        let pq = pq();
        let there = sixteen_on_the_gpu(&fg, (w, h), &samples, (10, pq));
        let mut run = |v: serde_json::Value| {
            let steps = chain(v).gpu_steps16((w, h), 0.0);
            fg.run16(&steps, &there).unwrap().expect("filtered there")
        };

        let got = run(json!([{"type": "correct", "gamma": 1.5}]));
        let desc = got.gpu.as_ref().expect("on the GPU").picture.desc;
        let want = PictureDesc::sixteen(Fourcc::Shq2, w as u32, h as u32, 10).with_color(pq);
        assert_eq!(desc, want);
        assert_eq!(got.color, pq);
        let made = read16(&got);
        for (g, s) in made[0].iter().zip(&samples[0]) {
            let l = (f64::from(*s) / 256.0 - 16.0) / 219.0;
            let want = 16.0 + 219.0 * l.powf(1.5);
            let g = f64::from(*g) / 256.0;
            assert!((g - want).abs() < 0.02, "{s}: {g} for {want}");
        }
        // (No colour is changed by it: those are the ones that came.)
        assert_eq!(made[1..], samples[1..]);
        let mut steps = made[0][..w].to_vec();
        steps.dedup();
        assert_eq!(steps.len(), w, "each step of 10 bits is one still");

        let lut = json!([{"type": "lut", "file": file}]);
        let d = apart(&read16(&run(lut)), &samples);
        // (A chroma sample is the mean of its two pixels', the second between it and the next:
        // a quarter of a step of 10 bits where the colour moves by one.)
        assert!(d < 0.08, "a LUT that changes nothing: {d} levels off");

        // A key: the alpha beside it, straight, the picture as it was.
        let got = run(json!([{"type": "luma_key", "min": 0.5}]));
        assert_eq!(got.gpu.as_ref().unwrap().picture.desc.layout, Fourcc::Shq7);
        assert!(got.a.as_ref().is_some_and(Vec::is_empty));
        let made = read16(&got);
        assert_eq!(made[..3], samples[..]);
        assert_eq!((made[3][0], made[3][w - 1]), (0, 255 << 8));
    }

    /// An 8-bit picture of an HDR source is still one after its filters, on the GPU and here,
    /// with a key's alpha and without: an HDR program takes its samples as they are, not as
    /// SDR's.
    #[test]
    fn a_filtered_hdr_picture_is_still_hdr() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(mut gpu) = gpu() else { return };
        let mut fg = gpu.filter_gpu();
        let (w, h) = (64, 64);
        let mut program = |f: &Frame| {
            let program = crate::gpu::Layer::fitted(Arc::new(f.clone()), w, h);
            gpu.set_hdr(Transfer::Pq);
            gpu.compose(&crate::gpu::Scene {
                width: w,
                height: h,
                program,
                transition: None,
                ftb: 0.0,
                pattern: None,
                stinger: None,
            })
            .unwrap();
            gpu.take_hdr().map(|(samples, _)| samples)
        };
        for v in [
            json!([{"type": "correct", "gamma": 1.2}]),
            json!([{"type": "luma_key", "min": 0.3, "min_smooth": 0.2}]),
        ] {
            let c = chain(v.clone());
            let steps = c.gpu_steps((w, h), AT);
            let mut here = picture(w, h, false);
            let mut there = on_the_gpu(&fg, &here);
            (here.color, there.color) = (pq(), pq());
            let want = c.apply(&here, AT);
            assert_eq!(want.color, pq(), "{v}: on the CPU");
            let stayed = fg.run(&steps, &there).unwrap();
            assert!(stayed.gpu.is_some() && stayed.color == pq(), "{v}");
            assert_eq!(stayed.pixels().color, pq(), "{v}: read back");
            let back = fg.run(&steps, &here).unwrap();
            assert!(back.gpu.is_none() && back.color == pq(), "{v}");
            let Some(hdr) = program(&want) else {
                idn_common::testing::skip("gpu-feature", "no HDR program on this GPU");
                return;
            };
            // (Each sample as it is, in the upper bits of 16.)
            let luma = hdr.iter().zip(want.y());
            let off = luma.map(|(s, y)| s.abs_diff(u16::from(*y) << 8)).max();
            assert!(off.is_some_and(|d| d <= 64), "{v}: {off:?}");
            assert!(program(&stayed).as_ref() == Some(&hdr), "{v}: on the GPU");
            assert!(program(&back).as_ref() == Some(&hdr), "{v}: read back");
        }
    }

    /// A picture with its 16 bits beside its 8 is filtered from the 16 where the two are the
    /// same values, and from the 8 where those were made the program's colours; a picture that
    /// only its 8 bits are on this GPU of, from those.
    #[test]
    fn the_16_bits_beside_a_picture_are_filtered() {
        use crate::frame::Original;
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(gpu) = gpu() else { return };
        if idn_common::switches::on("IDN_SWITCHER_FILTERS_CPU") {
            idn_common::testing::skip("host", "IDN_SWITCHER_FILTERS_CPU is set");
            return;
        }
        let fg = gpu.filter_gpu();
        let pool = GpuFilters::default();
        pool.install(gpu.filter_gpu());
        let c = chain(json!([{"type": "luma_key", "min": 0.3, "min_smooth": 0.2}]));
        let pic = picture(64, 16, false);
        let sdr = ColorConfig::default();
        let filtered = |color, of, change: &dyn Fn(&mut GpuPicture)| {
            let deep = sixteen_on_the_gpu(&fg, (64, 16), &widened(&pic), (10, of));
            let mut g = deep.gpu.as_ref().expect("on the GPU").picture.clone();
            change(&mut g);
            let deep = Frame::on_gpu(g, fg.hand(), Arc::default());
            let mut f = on_the_gpu(&fg, &pic);
            f.color = color;
            f.original = Some(Arc::new(Original {
                color: of,
                samples: Samples::OnGpu(deep.gpu.clone().expect("on the GPU")),
            }));
            let got = pool.apply(&c, &f, AT).expect("filtered there");
            assert!(got.original.is_none() && got.a.is_some());
            let depth = got.gpu.as_ref().expect("left there").picture.desc.depth;
            (depth, got.color)
        };
        let same = |_: &mut GpuPicture| {};
        assert_eq!(filtered(sdr, sdr, &same), (Depth::Sixteen, sdr));
        assert_eq!(filtered(pq(), pq(), &same), (Depth::Sixteen, pq()));
        assert_eq!(filtered(sdr, pq(), &same), (Depth::Eight, sdr));
        // (Its 16 bits laid out as the filters can't read them.)
        let odd = |p: &mut GpuPicture| p.planes[1].row_bytes = 33;
        assert_eq!(filtered(sdr, sdr, &odd), (Depth::Eight, sdr));
    }

    /// Keys by colour, between the cells of their tables: the key's colour goes, one far from
    /// it stays, and between them the coverage only grows.
    #[test]
    fn a_colour_key_on_16_bits() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(gpu) = gpu() else { return };
        let mut fg = gpu.filter_gpu();
        let (w, h) = (256, 1);
        let key = crate::frame::Ycc::from_rgb(0, 200, 0);
        // From the key's colour to a grey far from it.
        let to = [180.0, 128.0, 128.0];
        let plane = |n: usize, a: u8, b: f64| -> Vec<u16> {
            let step = |i: usize| f64::from(a) + (b - f64::from(a)) * i as f64 / (n - 1) as f64;
            (0..n).map(|i| (step(i) * 256.0) as u16).collect()
        };
        let samples = vec![
            plane(256, key.0, to[0]),
            plane(128, key.1, to[1]),
            plane(128, key.2, to[2]),
        ];
        let usual = (16, ColorConfig::default());
        let there = sixteen_on_the_gpu(&fg, (w, h), &samples, usual);
        let v = json!([{"type": "colour_key", "colour": "#00c800", "similarity": 0.1,
                        "smoothness": 0.2}]);
        let steps = chain(v).gpu_steps16((w, h), 0.0);
        let got = read16(&fg.run16(&steps, &there).unwrap().expect("filtered there"));
        assert_eq!(got[..3], samples[..]);
        // (Two pixels share a chroma sample: every other one is looked at.)
        let cover: Vec<u16> = got[3].iter().step_by(2).copied().collect();
        assert_eq!((cover[0], cover[127]), (0, 255 << 8));
        assert!(cover.windows(2).all(|p| p[1] + 8 >= p[0]), "{cover:?}");
        let mut levels = cover.clone();
        levels.dedup();
        assert!(levels.len() > 16, "a soft edge: {levels:?}");
    }

    /// What the runner can't read where it lies is left to the CPU, the GPU not given up:
    /// planes past their buffer, a chroma of full width. (On the CPU: read back in 8 bits.)
    #[test]
    fn a_16_bit_picture_laid_out_otherwise_is_the_cpus() {
        let _one = crate::GPU_TESTS.lock_ok();
        let Some(gpu) = gpu() else { return };
        let mut fg = gpu.filter_gpu();
        let pic = picture(32, 8, false);
        let usual = (16, ColorConfig::default());
        let good = sixteen_on_the_gpu(&fg, (32, 8), &widened(&pic), usual);
        let c = chain(json!([{"type": "correct", "gamma": 1.2}]));
        let steps = c.gpu_steps16((32, 8), 0.0);
        let mut run = |change: &dyn Fn(&mut GpuPicture)| {
            let g = good.gpu.as_ref().expect("on the GPU");
            let mut p = g.picture.clone();
            change(&mut p);
            let f = Frame::on_gpu(p, g.hand.clone(), Arc::default());
            fg.run16(&steps, &f).unwrap().is_some()
        };
        assert!(run(&|_| {}));
        assert!(!run(&|p| p.planes[2].offset += 1 << 20));
        assert!(!run(&|p| p.planes[1].width = 32));
        assert!(!run(&|p| p.planes[1].row_bytes = 33));
        assert!(!run(&|p| p.planes.truncate(2)));
        assert!(fg.run16(&[], &good).is_err());
    }
}
