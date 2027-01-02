//! The compositor on the GPU (spec/extensions/idn-switcher.md §S.9, stage 3): the program
//! bus with its transition (a stinger's clip over it) and fade to black in one compute pass
//! (`compose.wgsl`), through wgpu (Vulkan, DX12 or Metal). Pictures go up as they are
//! (each layer's planes as bytes, scaled and letterboxed in the shader) and only when
//! they change; the program comes back as planes. The arithmetic is the CPU's
//! (`compose.rs`): a picture that isn't scaled comes out the same to the bit (but for a
//! circle wipe's soft edge, within a step).
//!
//! That is the coded way ([`Mixing::Coded`]). Beside it the program can be mixed in linear
//! light ([`Mixing::Linear`], `gpu/mix.rs`).

use crate::compose::{Direction, Kind};
use crate::frame::{Frame, Sampling};
pub use crate::gpu_hdr::HdrProgram;
use crate::gpu_hdr::PendingHdr;
use idn_common::sync::LockOk as _;
use idn_open_protocol::color::linear::Shoulder;
use idn_open_protocol::gpu::GpuPicture;
use idn_open_protocol::picture::PictureDesc;
pub use read_later::ReadLater;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

mod setup;
pub(crate) use setup::{GpuSeed, memory_of};
mod mix;
pub(crate) use mix::MixPasses;
pub use mix::Mixing;
mod own_turn;
pub use own_turn::OwnTurn;
mod program_out;
mod read_later;
mod unpack;
mod upload;
pub(crate) use upload::{PictureUpload, Way, layout_of, write_planes};
mod working;

/// Layers: program, preview, and a transition's material (a luma wipe's pattern or a
/// stinger's clip). Global layers (§S.5) are drawn into the scenes, not here.
pub(crate) const LAYERS: usize = 3;
/// The largest program, and the most a picture may take in its region (2160p with alpha).
const MAX_PIXELS: usize = 3840 * 2160;
const REGION_BYTES: usize = MAX_PIXELS * 3;
const WORKGROUP: u32 = 8;
/// The compositor's globals (`compose.wgsl`'s `Globals`): five vec4 of 4-byte values.
pub(crate) const GLOBALS: u64 = 80;

/// A picture placed in the program.
#[derive(Clone)]
pub struct Layer {
    /// The picture as it arrived (any size).
    pub pic: Arc<Frame>,
    /// Where it goes: x (even), y, width, height in program pixels.
    pub rect: (usize, usize, usize, usize),
    /// The part shown: x0, y0, x1, y1 as fractions.
    pub crop: (f32, f32, f32, f32),
}

impl Layer {
    /// The whole picture fitted into `w` × `h` (aspect kept, centred), as `Frame::fitted`.
    pub fn fitted(pic: Arc<Frame>, w: usize, h: usize) -> Layer {
        let rect = if (pic.width, pic.height) == (w, h) {
            (0, 0, w, h)
        } else {
            idn_open_protocol::scale::Letterbox::fit(pic.width, pic.height, w, h, 1).rect()
        };
        Layer {
            pic,
            rect,
            crop: (0.0, 0.0, 1.0, 1.0),
        }
    }

    /// Shown at its own size, whole: read as it is, not scaled.
    fn exact(&self) -> bool {
        (self.rect.2, self.rect.3) == (self.pic.width, self.pic.height)
            && self.crop == (0.0, 0.0, 1.0, 1.0)
    }
}

/// One program frame to make.
pub struct Scene {
    pub width: usize,
    pub height: usize,
    pub program: Layer,
    /// The transition under way: the preview, its kind, the position (0–1).
    pub transition: Option<(Layer, Kind, f32)>,
    pub ftb: f32,
    /// A luma wipe's pattern (with `transition`'s `Kind::Luma`), fitted to the frame.
    pub pattern: Option<Layer>,
    /// A stinger's clip, keyed over the bus (§S.14).
    pub stinger: Option<Layer>,
}

/// How the compositor makes its chroma this frame (§S.2a, set by the switcher each frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutChroma {
    /// Composed in 4:2:2, written as 4:2:2 (as always).
    #[default]
    S422,
    /// Composed in 4:2:0 and written so: the program for outputs that take 4:2:0 (streams,
    /// recordings, receivers that say they take 4:2:0), with no step down in their
    /// encoders. 4:2:0 pictures on the GPU or as
    /// coefficients go into their regions with their chroma rows as they came.
    S420,
    /// Composed in 4:2:0, written as 4:2:2 with each chroma row twice: the one
    /// up-conversion, made in the same pass, for outputs that need 4:2:2 (a SpeedHQ
    /// receiver that doesn't take 4:2:0: an NDI one), shared by all of them.
    S420As422,
}

impl OutChroma {
    /// Composed in 4:2:0.
    pub fn is_420(self) -> bool {
        self != OutChroma::S422
    }

    /// The shader's output mode (`compose.wgsl`'s `g.size.w`).
    fn code(self) -> u32 {
        match self {
            OutChroma::S422 => 0,
            OutChroma::S420 => 1,
            OutChroma::S420As422 => 2,
        }
    }

    /// The program's layout as written.
    pub fn sampling(self) -> Sampling {
        match self {
            OutChroma::S420 => Sampling::S420,
            _ => Sampling::S422,
        }
    }
}

/// A buffer the GPU maps for the CPU, and whether that has happened.
pub(crate) struct Mapped {
    pub(crate) buffer: wgpu::Buffer,
    pub(crate) ready: Arc<AtomicBool>,
    /// Its last mapping failed: waiting for it would never end.
    failed: Arc<AtomicBool>,
}

impl Mapped {
    pub(crate) fn new(
        device: &wgpu::Device,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
        mapped: bool,
    ) -> Mapped {
        Mapped {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: mapped,
            }),
            ready: Arc::new(AtomicBool::new(mapped)),
            failed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Waits until it is mapped (`Err` if it can't be).
    pub(crate) fn wait(
        &self,
        device: &wgpu::Device,
        submission: Option<wgpu::SubmissionIndex>,
    ) -> Result<(), String> {
        // Done by now, mostly: a look then, which waits for nothing, tells.
        if !self.ready.load(Ordering::Acquire) {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        while !self.ready.load(Ordering::Acquire) {
            if self.failed.load(Ordering::Acquire) {
                return Err("GPU: a buffer could not be mapped".into());
            }
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: submission.clone(),
                    timeout: Some(WAIT),
                })
                .map_err(|e| format!("GPU: {e}"))?;
        }
        Ok(())
    }

    /// Asks for it to be mapped once the work submitted so far is done.
    pub(crate) fn map(&self, mode: wgpu::MapMode) {
        self.ready.store(false, Ordering::Release);
        self.failed.store(false, Ordering::Release);
        let (ready, failed) = (self.ready.clone(), self.failed.clone());
        self.buffer.slice(..).map_async(mode, move |r| match r {
            Ok(()) => ready.store(true, Ordering::Release),
            Err(_) => failed.store(true, Ordering::Release),
        });
    }
}

/// What a turn of the frame clock does, by how far the GPU is with the frame before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// That frame is done: it is read out and the next one started.
    Go,
    /// Not done yet: nothing is started or read out this turn.
    Late,
    /// Not done after so long that the GPU has failed.
    Stuck,
}

/// What [`Gpu::compose_now`] read out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Came {
    /// The frame it was given.
    This,
    /// The one before: the GPU isn't done with this one yet, or this one waits its turn
    /// ([`OwnTurn`]).
    Before,
    /// Nothing: this one isn't to go out yet, and none was before it.
    Nothing,
}

/// The turn's part, of a frame that is `done` or not, `age` after it was started, with
/// a GPU given up after `limit`.
fn turn(done: bool, age: Duration, limit: Duration) -> Turn {
    match done {
        true => Turn::Go,
        false if age < limit => Turn::Late,
        false => Turn::Stuck,
    }
}

/// A frame submitted and not yet read out: which readback buffer, its size.
struct Pending {
    index: usize,
    /// When it was submitted.
    at: std::time::Instant,
    submission: Option<wgpu::SubmissionIndex>,
    size: (usize, usize),
    /// Its program was copied into `share[index]` too (a GPU of its own memory, §E.27).
    shared: bool,
    /// Read back into this memory (not when the program stays on the GPU only).
    read: bool,
    /// Handed to its receivers to read ([`Gpu::read_later`]).
    later: bool,
    /// Its chroma as written (4:2:0 planes only for [`OutChroma::S420`]).
    sampling: Sampling,
}

pub struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    globals: wgpu::Buffer,
    layers: wgpu::Buffer,
    out: wgpu::Buffer,
    /// Two of each on the way up and down, so one frame's pictures are written and the
    /// one before it read out while the GPU works on a third.
    readback: [Mapped; 2],
    staging: [Mapped; 2],
    /// The pictures, in regions of `region` bytes, and what each region holds (per set
    /// of pictures: one, or two when unified).
    pics: wgpu::Buffer,
    region: usize,
    /// Frames in a row the scene's pictures were smaller than `region` while the HDR pass
    /// didn't fit.
    small_for: u32,
    held: [Vec<Option<Arc<Frame>>>; 2],
    /// Per region: its HDR picture was copied up raw (a luma wipe's pattern), not lifted;
    /// a picture wanted the other way is uploaded again.
    held_raw: [Vec<bool>; 2],
    /// One memory (an integrated GPU, wgpu's `MAPPABLE_PRIMARY_BUFFERS`): the pictures are
    /// written straight into the buffers the shader reads (`staging`, taking turns, each
    /// with its own pictures) and the program read straight from the one it writes
    /// (`readback`), with no copies between them on the GPU: at 2160p those were 150 MB
    /// a frame through the memory the CPU's own copies need. Else (`pics`, `out`) through
    /// staging and readback copies.
    unified: bool,
    /// This frame's copies from staging to the pictures.
    copies: Vec<(u64, u64)>,
    /// This frame's pictures that came as coefficients or are kept on the GPU (§E.27), on
    /// their way into their regions.
    ways: PictureUpload,
    /// Which staging and readback buffers the next frame uses.
    next: usize,
    /// The readback buffer the frame last read out is in, while it stays there (one
    /// memory: the buffer the shader wrote), for its output to share GPU to GPU (§E.27).
    last_out: Option<usize>,
    /// Shrinks the program on the GPU for the multiview's tile
    /// ([`program_small_on_gpu`](Self::program_small_on_gpu)), made when first needed.
    shrink: Option<idn_open_protocol::gpu::PlaneShrink>,
    /// Receivers on this machine take the program GPU to GPU (set by the switcher each
    /// frame). On a GPU of its own memory the program's buffer holds the next frame by the
    /// time one is sent, so each frame is copied, on the GPU, into one of these two
    /// buffers, kept until that frame's turn comes round again.
    pub share_program: bool,
    /// Nothing wants the program's samples in this memory (set by the switcher each
    /// frame): it stays on the GPU, never read back (a 2160p program was 17 MB copied out
    /// each frame for a receiver taking it on the GPU, and for nobody once nothing took
    /// it). Its frames come out with their sizes and no samples.
    pub gpu_only: bool,
    /// An HDR program's frame whose 16-bit pass runs isn't read back in 8 bits (set by the
    /// switcher each frame, while nothing takes the 8-bit program's samples here: the
    /// program goes out from the 16-bit picture, and the multiview is idle or has its tile
    /// from [`program_small_on_gpu`](Self::program_small_on_gpu)). Its frame
    /// comes out with its sizes and no samples, as with `gpu_only`. A frame whose 16-bit
    /// pass doesn't run (too large for it) is read as `gpu_only` says: the CPU makes it
    /// HDR from those samples (each 2160p frame was read back and dropped).
    pub hdr_skips_8bit: bool,
    /// Nothing wants an HDR program's 16-bit samples in this memory (set by the switcher each
    /// frame): it stays on the GPU, for its output to send from there
    /// ([`HdrProgram::picture`]). A frame mixed the coded way is read back all the same unless it
    /// is made a picture there ([`hdr_on_gpu`](Self::hdr_on_gpu)).
    pub hdr_gpu_only: bool,
    /// Something takes an HDR program's 16-bit picture on the GPU (set by the switcher each
    /// frame): one mixed the coded way is then made a picture of its own there, in a pass more.
    /// (One mixed in linear light is one in any case.)
    pub hdr_on_gpu: bool,
    /// Nothing takes an HDR program at all (set by the switcher each frame): one mixed the coded
    /// way, which leaves the GPU only through this memory, isn't read back either. It comes out
    /// with neither samples nor a picture.
    pub hdr_unwanted: bool,
    /// Only receivers want the program's samples (set by the switcher each frame): its frames
    /// come out with their sizes and no samples, and with what reads them where the GPU wrote
    /// them ([`take_read_later`](Self::take_read_later)), on the receivers' own threads.
    pub read_later: bool,
    /// The longest the GPU is waited for to give such a frame to read (the switcher: a few
    /// frames). The other receivers of this machine's shared memory wait as long.
    pub read_wait: Duration,
    /// The buffers such frames are out in, and what reads the one that came out last.
    places: Arc<read_later::Places<Mapped>>,
    to_read: Option<Arc<ReadLater>>,
    /// On one memory, the buffer the frame that came out last went out in: the GPU takes it
    /// from there ([`program_on_gpu`](Self::program_on_gpu)) until it is sent.
    went_in: Option<wgpu::Buffer>,
    /// How this frame's chroma is made (§S.2a; set by the switcher each frame). With an
    /// HDR program the 8-bit pass is always 4:2:2 (its pictures go up 4:2:2 to be lifted);
    /// the 16-bit pass's chroma is [`hdr_420`](Self::hdr_420)'s.
    pub out_chroma: OutChroma,
    /// An HDR program's 16-bit pass writes 4:2:0 (P016: each chroma row the mean, rounded
    /// up, of the two 4:2:2 rows it replaces, as for 8 bits), else 4:2:2 (P216). Set by the
    /// switcher each frame: on while the program output takes 4:2:0 (§S.2a).
    pub hdr_420: bool,
    /// How this frame is mixed (set by the switcher each frame; coded unless it says so). In
    /// linear light an SDR program that is one picture at its own size is still composed the
    /// coded way, which gives its samples as they are; `OutChroma::S420As422` is written with
    /// a chroma row of its own for each row; and an HDR program's 8-bit picture is made from
    /// the same mix as its 16-bit one.
    pub mixing: Mixing,
    /// How the linear mix brings light above the SDR white under it: an HDR picture in an SDR
    /// program, and an HDR program's 8-bit picture. (Set by the switcher each frame.)
    pub shoulder: Shoulder,
    /// The linear mix's passes and pictures, once asked for.
    linear: Option<mix::LinearMix>,
    /// The held regions were made for a 4:2:0 compositor (4:2:0 pictures kept so): when
    /// that changes, every picture goes up again.
    held_420: bool,
    /// The held regions' pictures were lifted for the coded HDR program too: likewise.
    held_lifted: bool,
    /// The chroma of the frame last read out ([`last_out`](Self::last_out)'s), and of the
    /// one last written into `out`.
    last_sampling: Sampling,
    out_sampling: Sampling,
    share: Option<[wgpu::Buffer; 2]>,
    /// A program passed through as it came (not composed), uploaded for receivers on this
    /// machine that take it on the GPU: once here instead of once in each of them.
    passed: Option<wgpu::Buffer>,
    /// The picture last written into `passed`: the same one again (a still, a slide, a
    /// paused file) isn't written again (each frame was, 4 MB at 1080p).
    passed_from: std::sync::Weak<Frame>,
    /// Frames submitted and not yet read out, oldest first (at most two).
    in_flight: VecDeque<Pending>,
    size: (usize, usize),
    /// The adapter, for the state: "AMD Radeon 680M (Vulkan)".
    pub name: String,
    /// The last frame's time (ms): pictures written for upload, waiting for the GPU, the
    /// planes read out.
    pub timing: (f64, f64, f64),
    /// Programs read back into this memory since the start, of 8 bits and of 16 (those
    /// receivers read are counted with `places`).
    reads: u64,
    /// The GPU's first complaint since the last frame (wgpu's default panics: the frame
    /// clock stopped, and the program with it).
    errors: Arc<std::sync::Mutex<Option<String>>>,
    /// An HDR program's pass beside the 8-bit one (R.24, `gpu_hdr`), once asked for.
    hdr: Option<crate::gpu_hdr::HdrPath>,
    /// With it: what makes its coded program a picture on the GPU.
    unpack: Option<unpack::Unpack>,
    /// The luma wipe's pattern of the frame being uploaded (HDR: copied, not lifted).
    raw_lift: Option<Arc<Frame>>,
}

pub(crate) fn round4(n: usize) -> usize {
    n.div_ceil(4) * 4
}

const WAIT: Duration = Duration::from_secs(2);

/// Polls until `m` is mapped.
fn wait_mapped(device: &wgpu::Device, m: &Mapped) -> Result<(), String> {
    m.wait(device, None)
}

/// A program shrunk by [`Gpu::program_small_on_gpu`] (`w` × `h`), read back through
/// `kept`, as 4:2:2 (a 4:2:0 program's small picture has its chroma rows written twice
/// here).
pub fn read_small(
    small: &idn_open_protocol::gpu::GpuPicture,
    hand: &idn_open_protocol::gpu::GpuHandIn,
    w: usize,
    h: usize,
    kept: &idn_open_protocol::gpu::ReadBuffers,
) -> Option<Frame> {
    let half = small.planes.get(1).is_some_and(|c| (c.height as usize) < h);
    let mut p = small.read_planes_kept(hand, kept).ok()?.into_iter();
    let s = if half { Sampling::S420 } else { Sampling::S422 };
    let f = Frame::from_planes(w, h, s, p.next()?, p.next()?, p.next()?);
    Some(f.into_422())
}

/// Whether `p` goes into its region at 4:2:0 in a frame composed in 4:2:0 (`s420`): a
/// 4:2:0 picture on the GPU (its planes copied there in whole words) or as coefficients,
/// its chroma rows as they came, not each written twice.
pub(crate) fn kept_420(p: &Frame, s420: bool) -> bool {
    if !s420 {
        return false;
    }
    if let Some(c) = &p.coefs {
        return c.fourcc == idn_open_protocol::shq::Fourcc::Shq0;
    }
    let (w, cw) = (p.width, Frame::chroma_width(p.width));
    p.gpu.as_ref().is_some_and(|g| {
        w.is_multiple_of(4)
            && cw.is_multiple_of(4)
            && g.picture
                .planes
                .get(1)
                // Exactly the rows a 4:2:0 region holds: one with more (padded) would
                // run into the next plane, one with fewer leave the last frame's (bug run
                // 2026-12-08-1 B1); those are read back instead.
                .is_some_and(|c| c.height as usize == p.height.div_ceil(2) && p.height > 1)
    })
}

impl Gpu {
    /// An HDR program (R.24): each frame also composed in the HDR space from 16-bit
    /// pictures and read back as P216 ([`take_hdr`](Self::take_hdr)); `Sdr`: none.
    pub fn set_hdr(&mut self, transfer: idn_open_protocol::color::Transfer) {
        self.hdr = (transfer != idn_open_protocol::color::Transfer::Sdr)
            .then(|| crate::gpu_hdr::HdrPath::new(&self.device, &self.layout, transfer));
        // (Made now, not as the first recorder comes: its shader takes a while to compile.)
        self.unpack = (self.hdr.is_some()).then(|| unpack::Unpack::new(&self.device));
        // Every picture up again, to be lifted.
        self.held = [vec![None; LAYERS], vec![None; LAYERS]];
    }

    /// The HDR program last read back, once, and whether it is 4:2:0: P216 (`width ×
    /// height × 2` samples) or P016 (`width × (height + ceil(height / 2))`, written so
    /// while [`hdr_420`](Self::hdr_420) was on). `None` too for one that stayed on the GPU
    /// ([`take_hdr_program`](Self::take_hdr_program)).
    pub fn take_hdr(&mut self) -> Option<(Vec<u16>, bool)> {
        let p = self.take_hdr_program()?;
        Some((p.samples?, p.is_420))
    }

    /// The HDR program that came out with the last frame, once: here, on the GPU, or both.
    pub fn take_hdr_program(&mut self) -> Option<HdrProgram> {
        self.hdr.as_mut()?.last.take()
    }

    /// Programs read back into this memory since the start: none while all that takes them
    /// does so on the GPU.
    pub fn read_backs(&self) -> u64 {
        self.reads + self.places.reads()
    }

    /// How long a receiver's thread took to read the last program left to it; `None` while none
    /// is ([`read_later`](Self::read_later)).
    pub fn read_later_took(&self) -> Option<Duration> {
        self.places.last().filter(|_| self.read_later)
    }

    /// Forgets how long the last reading took, as programs are left to receivers again, or no
    /// more.
    pub fn read_later_anew(&self) {
        self.places.begin_anew();
    }

    /// A drawer of scenes on this compositor's device (§S.12, stage 1e).
    pub fn scene_drawer(&self) -> crate::gpu_scene::SceneGpu {
        crate::gpu_scene::SceneGpu::new(self.hand_in(), self.ways.sibling(), self.errors.clone())
    }

    /// A runner of inputs' filters on this compositor's device (§S.23).
    pub fn filter_gpu(&self) -> crate::gpu_filter::FilterGpu {
        crate::gpu_filter::FilterGpu::new(self.hand_in(), self.ways.sibling(), self.errors.clone())
    }

    /// Whether pictures reconstructed here are as the CPU's (f64) or within a step.
    pub fn precision(&self) -> crate::idct::Precision {
        self.ways.precision()
    }

    /// Makes the frame.
    pub fn compose(&mut self, s: &Scene) -> Result<Frame, String> {
        let mut f = Frame::empty();
        self.compose_into(s, &mut f)?;
        Ok(f)
    }

    /// Makes the frame into `f` and waits for it; `f`'s planes' memory is used again (a
    /// new frame's first touch of 25 MB at 2160p costs milliseconds).
    pub fn compose_into(&mut self, s: &Scene, f: &mut Frame) -> Result<(), String> {
        self.submit(s)?;
        while self.finish(f)? {}
        self.check()
    }

    /// `Err` with what the GPU refused since the last check.
    fn check(&self) -> Result<(), String> {
        match self.errors.lock_ok().take() {
            Some(e) => Err(format!("GPU: {e}")),
            None => Ok(()),
        }
    }

    /// Pipelined: starts frame `s` on the GPU and reads the frame started before it into
    /// `f` (false for the first, when there is none), so that the CPU's part of one frame
    /// and the GPU's of the next run at once. The program is a frame late.
    pub fn compose_next(&mut self, s: &Scene, f: &mut Frame) -> Result<bool, String> {
        self.last_out = None;
        self.submit(s)?;
        let ready = if self.in_flight.len() > 1 {
            self.finish(f)?
        } else {
            false
        };
        self.check()?;
        Ok(ready)
    }

    /// Not pipelined: starts frame `s` on the GPU and reads it into `f` in the same turn, once
    /// it is done within `grace` (looked for, never one long wait). Not done by then it stays on
    /// the GPU, and the one left there the turn before is read in its place: a GPU that takes
    /// too long gives its frames one late, as [`compose_next`](Self::compose_next) does, not
    /// none. They stay a turn late until `own` says that this one goes out itself: the one
    /// left there is then let go. `held`: the frame before waits elsewhere.
    pub fn compose_now(
        &mut self,
        s: &Scene,
        f: &mut Frame,
        grace: Duration,
        own: &mut OwnTurn,
        held: bool,
    ) -> Result<Came, String> {
        self.last_out = None;
        self.submit(s)?;
        let t0 = std::time::Instant::now();
        let busy = self.behind(grace)?;
        let looked = t0.elapsed().as_secs_f64() * 1000.0;
        let before = self.in_flight.len() > 1;
        let came = if own.now(!busy, before || held) {
            self.let_go(1, f)?;
            self.finish(f)?;
            Came::This
        } else if before {
            self.finish(f)?;
            Came::Before
        } else {
            Came::Nothing
        };
        self.timing.1 += looked;
        self.check()?;
        Ok(came)
    }

    /// Whether a frame it was given hasn't been read out.
    pub fn waits(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Lets go of the frames still in flight but for the newest `keep`, waiting for them (`f`:
    /// room to read them into): nothing of them is left to be taken for a newer one's.
    pub fn let_go(&mut self, keep: usize, f: &mut Frame) -> Result<(), String> {
        while self.in_flight.len() > keep {
            self.finish(f)?;
            self.to_read = None;
            let _ = self.take_hdr_program();
        }
        self.last_out = None;
        Ok(())
    }

    /// Whether the GPU is still busy with the frame [`compose_next`](Self::compose_next) or
    /// [`take_last`](Self::take_last) would read out, after looking for up to `grace`
    /// (never one long wait): the caller's turn then goes by without a new frame, and
    /// neither of them is called, as they would wait. `Err` once the GPU has been busy with
    /// it for 2 s: it has failed.
    pub fn behind(&self, grace: Duration) -> Result<bool, String> {
        let Some(p) = self.in_flight.back() else {
            return Ok(false);
        };
        let t0 = std::time::Instant::now();
        let done = idn_open_protocol::gpu::look_until(
            grace,
            idn_open_protocol::gpu::LOOK_EVERY,
            || t0.elapsed(),
            std::thread::sleep,
            || idn_open_protocol::gpu::submission_done(&self.device, &p.submission),
        );
        match turn(done, p.at.elapsed(), WAIT) {
            Turn::Go => Ok(false),
            Turn::Late => Ok(true),
            Turn::Stuck => Err("GPU: a frame wasn't done in time".into()),
        }
    }

    /// Reads the frames still in flight, the last into `f` (false if there were none): the
    /// program goes on without the compositor (its picture as it is), so none is read out
    /// stale when composing starts again.
    pub fn take_last(&mut self, f: &mut Frame) -> Result<bool, String> {
        self.last_out = None;
        let mut got = false;
        while !self.in_flight.is_empty() {
            got = self.finish(f)?;
        }
        Ok(got)
    }

    /// Starts frame `s`.
    fn submit(&mut self, s: &Scene) -> Result<(), String> {
        // (A frame left to be read and not taken: nobody has it.)
        (self.to_read, self.went_in) = (None, None);
        let (w, h) = (s.width, s.height);
        if (w, h) != self.size {
            // Frames under way at the old size are let go with their buffers: read later,
            // they waited on the new ones, never mapped. The
            // pipelined caller then has no frame ready this once, as at the start.
            self.in_flight.clear();
            if let Some(hp) = self.hdr.as_mut() {
                hp.pending.clear();
            }
            (self.out, self.readback) = Gpu::outputs(&self.device, w, h, self.unified);
            self.share = None;
            self.size = (w, h);
            self.places.another_size();
        }
        let i = self.next;
        let (ys, cs) = Gpu::strides(w);
        // The chroma this frame (§S.2a): an HDR program's 8-bit pass always 4:2:2 (its
        // 16-bit pass's: `hdr_420`).
        let out_chroma = if self.hdr.is_some() {
            OutChroma::S422
        } else {
            self.out_chroma
        };
        let s420 = out_chroma.is_420();
        let ch = out_chroma.sampling().chroma_height(h);
        let t0 = std::time::Instant::now();
        // The layers' table: 7 vec4 each (112 bytes).
        let mut table = vec![0u8; LAYERS * 112];
        let mut put = |i: usize, l: &Layer, opacity: f32, mode: f32, offs: [u32; 4]| {
            let p = &l.pic;
            let mut v: Vec<u8> = Vec::with_capacity(112);
            let f4 = |v: &mut Vec<u8>, a: [f32; 4]| {
                a.iter().for_each(|x| v.extend_from_slice(&x.to_le_bytes()))
            };
            let u4 = |v: &mut Vec<u8>, a: [u32; 4]| {
                a.iter().for_each(|x| v.extend_from_slice(&x.to_le_bytes()))
            };
            f4(
                &mut v,
                [
                    l.rect.0 as f32,
                    l.rect.1 as f32,
                    l.rect.2 as f32,
                    l.rect.3 as f32,
                ],
            );
            f4(&mut v, [l.crop.0, l.crop.1, l.crop.2, l.crop.3]);
            u4(
                &mut v,
                [
                    p.width as u32,
                    p.height as u32,
                    Frame::chroma_width(p.width) as u32,
                    p.a.is_some() as u32,
                ],
            );
            u4(&mut v, offs);
            // (No border: the table keeps its place for one.)
            f4(&mut v, [0.0; 4]);
            f4(&mut v, [0.0; 4]);
            // Its chroma in its region at 4:2:0 (half the rows).
            let half = kept_420(p, s420);
            f4(
                &mut v,
                [
                    (opacity.clamp(0.0, 1.0) * 256.0).round(),
                    mode,
                    l.exact() as u32 as f32,
                    half as u32 as f32,
                ],
            );
            table[i * 112..(i + 1) * 112].copy_from_slice(&v);
        };
        let mut scene: Vec<&Arc<Frame>> = vec![&s.program.pic];
        scene.extend(s.transition.as_ref().map(|t| &t.0.pic));
        // The transition's material: a luma wipe's pattern, else a stinger's clip.
        let luma = matches!(&s.transition, Some((_, Kind::Luma { .. }, _)));
        let material = if luma {
            s.pattern.as_ref()
        } else {
            s.stinger.as_ref()
        };
        scene.extend(material.map(|m| &m.pic));
        // (A luma wipe's pattern is levels, not a picture: not lifted for HDR.)
        self.raw_lift = luma.then(|| material.map(|m| m.pic.clone())).flatten();
        // In linear light: its own pictures, made below from these or where they lie. (An SDR
        // program with nothing to mix goes through as it is.)
        let lit = if self.mixing == Mixing::Linear && (self.hdr.is_some() || !mix::plain(s)) {
            Some(self.light_up(s)?)
        } else {
            None
        };
        if self.mixing == Mixing::Coded
            && let Some(linear) = self.linear.as_mut()
        {
            linear.let_go();
        }
        let offs = match lit {
            // (The linear mix's table has no offsets.)
            Some(_) => vec![[0; 4]; scene.len()],
            None => self.upload(&scene, s420, self.hdr.is_some())?,
        };
        let mut offs = offs.into_iter();
        put(0, &s.program, 1.0, 0.0, offs.next().expect("program"));
        // Where a zoom's preview has grown to in the frame (none without one).
        let zoom = match &s.transition {
            Some((_, Kind::Zoom, t)) => crate::compose::zoom_rect(w, h, *t),
            _ => (0, 0, 0, 0),
        };
        let (kind, dir, soft, t) = match &s.transition {
            Some((l, kind, t)) => {
                // (A zoom's preview stays the bus it is: the shader scales the whole bus
                // picture, its bars too, into the zoom's rectangle, as the CPU does.)
                put(1, l, 1.0, 0.0, offs.next().expect("preview"));
                match kind {
                    Kind::Cut | Kind::Stinger(_) => (0.0, 0.0, 0.0, 0.0),
                    Kind::Mix => (1.0, 0.0, 0.0, *t),
                    // Without its pattern: a mix, as on the CPU.
                    Kind::Luma { soft, invert, .. } if s.pattern.is_some() => {
                        (4.0, *invert as u32 as f32, soft.clamp(0.0, 1.0), *t)
                    }
                    Kind::Luma { .. } => (1.0, 0.0, 0.0, *t),
                    Kind::Fade => (3.0, 0.0, 0.0, *t),
                    // (Nothing grown yet: the program alone.)
                    Kind::Zoom if zoom.2 < 2 || zoom.3 < 1 => (0.0, 0.0, 0.0, 0.0),
                    Kind::Zoom => (5.0, 0.0, 0.0, *t),
                    Kind::Wipe(d, soft) => {
                        let d = match d {
                            Direction::Left => 0.0,
                            Direction::Right => 1.0,
                            Direction::Down => 2.0,
                            Direction::Up => 3.0,
                            Direction::Circle => 4.0,
                        };
                        (2.0, d, *soft, *t)
                    }
                }
            }
            None => (0.0, 0.0, 0.0, 0.0),
        };
        let stinger_on = match material {
            Some(m) => {
                put(LAYERS - 1, m, 1.0, 1.0, offs.next().expect("material"));
                !luma
            }
            None => false,
        };
        let mut globals = Vec::with_capacity(GLOBALS as usize);
        let cw = Frame::chroma_width(w);
        for x in [w as u32, h as u32, cw as u32, out_chroma.code()] {
            globals.extend_from_slice(&x.to_le_bytes());
        }
        // (Cr after Cb's rows: half of them when written as 4:2:0.)
        for x in [
            ys as u32,
            cs as u32,
            (ys * h) as u32,
            (ys * h + cs * ch) as u32,
        ] {
            globals.extend_from_slice(&x.to_le_bytes());
        }
        for x in [
            kind,
            dir,
            soft,
            t.clamp(0.0, 1.0),
            s.ftb,
            s.transition.is_some() as u32 as f32,
            stinger_on as u32 as f32,
            0.0,
        ] {
            globals.extend_from_slice(&x.to_le_bytes());
        }
        for x in [zoom.0, zoom.1, zoom.2, zoom.3] {
            globals.extend_from_slice(&(x as f32).to_le_bytes());
        }
        self.queue.write_buffer(&self.globals, 0, &globals);
        self.queue.write_buffer(&self.layers, 0, &table);
        let (out, pics) = if self.unified {
            (&self.readback[i].buffer, &self.staging[i].buffer)
        } else {
            (&self.out, &self.pics)
        };
        let entries = [
            wgpu::BindGroupEntry {
                binding: 0,
                resource: self.globals.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: self.layers.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: out.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: pics.as_entire_binding(),
            },
        ];
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compose"),
            layout: &self.layout,
            entries: &entries,
        });
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("compose"),
            });
        // The new pictures up (the staging buffer is mapped again for its next turn).
        let uploaded = !self.copies.is_empty() || self.unified;
        if self.unified {
            // The shader reads it: unmapped, written or not (and mapped by now: the frame
            // two before, which used it, is done).
            wait_mapped(&self.device, &self.staging[i])?;
            self.staging[i].buffer.unmap();
        } else if uploaded {
            self.staging[i].buffer.unmap();
            for &(at, size) in &self.copies {
                enc.copy_buffer_to_buffer(&self.staging[i].buffer, at, &self.pics, at, size);
            }
        }
        // Pictures that came as coefficients or are kept on the GPU: into their regions
        // first.
        self.ways.record(&mut enc, pics)?;
        if lit.is_none() {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("compose"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups(
                (cs as u32).div_ceil(WORKGROUP),
                (h as u32).div_ceil(WORKGROUP),
                1,
            );
        }
        // HDR (R.24): this frame's new pictures lifted into the HDR space, then the same
        // composition there, as P216 or P016 (`hdr_420`), to its own readback.
        let hdr_420 = self.hdr_420;
        if let Some(u) = self.unpack.as_mut()
            && (lit.is_some() || !self.hdr_on_gpu)
        {
            u.let_go();
        }
        let hdr_desc = |transfer| {
            let layout = match hdr_420 {
                true => Sampling::S420.fourcc(),
                false => Sampling::S422.fourcc(),
            };
            PictureDesc::sixteen(layout, w as u32, h as u32, 16)
                .with_color(mix::hdr_colours(transfer))
        };
        let hdr_frame = if let Some(lit) = &lit {
            // One mix in linear light, and the 8-bit program made of it where the pass above
            // writes it; an HDR program's P216 or P016 of the same mix.
            let sampling = out_chroma.sampling();
            let eight = GpuPicture::new(
                Arc::new(out.clone()),
                self.program_planes_at(sampling).to_vec(),
                PictureDesc::eight(sampling.fourcc(), w as u32, h as u32),
            );
            let linear = self.linear.as_mut().expect("made by light_up");
            linear.record(&mut enc, lit, pics, (&self.globals, &self.layers), &eight)?;
            if let Some(hp) = self.hdr.as_mut() {
                let picture = linear.record_sixteen(&mut enc, hdr_desc(hp.transfer))?;
                let read = reads_sixteen(self.hdr_gpu_only, true);
                if read {
                    hp.ensure_out(&self.device, w, h, self.unified);
                    let down = &hp.readback[i].buffer;
                    if self.unified {
                        linear.pack(&mut enc, &picture, down)?;
                    } else {
                        linear.pack(&mut enc, &picture, &hp.out)?;
                        enc.copy_buffer_to_buffer(&hp.out, 0, down, 0, hp.out.size());
                    }
                }
                Some(PendingHdr {
                    index: i,
                    is_420: hdr_420,
                    read,
                    picture: Some(picture),
                })
            } else {
                None
            }
        } else if let Some(mut hp) = self.hdr.take_if(|h| h.fits) {
            hp.ensure_out(&self.device, w, h, self.unified);
            self.queue.write_buffer(&hp.layers, 0, &hp.table(&table));
            // Its globals: the 8-bit pass's, the chroma written 4:2:0 (1) or 4:2:2 (0).
            let mut g16 = globals.clone();
            g16[12..16].copy_from_slice(&u32::from(hdr_420).to_le_bytes());
            self.queue.write_buffer(&hp.globals, 0, &g16);
            let set = if self.unified { i } else { 0 };
            let pics16 = hp.pics[set].clone();
            hp.write_direct(&self.queue, &pics16);
            hp.record_lifts(&self.device, &mut enc, pics, &pics16, self.region);
            let out16 = if self.unified {
                hp.readback[i].buffer.clone()
            } else {
                hp.out.clone()
            };
            let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("compose hdr"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: hp.globals.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: hp.layers.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: out16.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: pics16.as_entire_binding(),
                    },
                ],
            });
            {
                let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("compose hdr"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&hp.compose);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups(
                    (cs as u32).div_ceil(WORKGROUP),
                    (h as u32).div_ceil(WORKGROUP),
                    1,
                );
            }
            let desc = hdr_desc(hp.transfer);
            let made = (self.unpack.as_mut())
                .filter(|_| self.hdr_on_gpu)
                .map(|u| u.record(&self.device, &mut enc, &out16, desc))
                .transpose();
            let read =
                !self.hdr_unwanted && reads_sixteen(self.hdr_gpu_only, matches!(made, Ok(Some(_))));
            if read && !self.unified {
                enc.copy_buffer_to_buffer(&hp.out, 0, &hp.readback[i].buffer, 0, hp.out.size());
            }
            self.hdr = Some(hp);
            Some(PendingHdr {
                index: i,
                is_420: hdr_420,
                read,
                picture: made?,
            })
        } else {
            None
        };
        let read = reads_8bit(self.gpu_only, hdr_frame.is_some(), self.hdr_skips_8bit);
        let later = read && self.read_later;
        // The readback buffer was read out and unmapped before its turn came again.
        if !self.unified && read {
            enc.copy_buffer_to_buffer(&self.out, 0, &self.readback[i].buffer, 0, self.out.size());
        }
        let shared = !self.unified && self.share_program;
        if shared {
            let size = self.out.size();
            let share = self.share.get_or_insert_with(|| {
                let b = || {
                    self.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("program shared"),
                        size,
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    })
                };
                [b(), b()]
            });
            enc.copy_buffer_to_buffer(&self.out, 0, &share[i], 0, size);
        } else if !self.share_program {
            self.share = None;
        }
        let submission = self.queue.submit([enc.finish()]);
        if let (Some(lit), Some(linear)) = (lit, self.linear.as_mut()) {
            linear.done(lit);
        }
        if uploaded {
            self.staging[i].map(wgpu::MapMode::Write);
        }
        if let (Some(frame), Some(hp)) = (hdr_frame, self.hdr.as_mut()) {
            if frame.read {
                hp.readback[i].map(wgpu::MapMode::Read);
            }
            hp.pending.push_back(frame);
        }
        // (One left to its receivers is mapped as it is read: the GPU may still take it from
        // there.)
        if read && !later {
            self.readback[i].map(wgpu::MapMode::Read);
        }
        // (The frame two before this one, which used these buffers, has been read out.)
        self.in_flight.push_back(Pending {
            index: i,
            at: std::time::Instant::now(),
            submission,
            size: (w, h),
            shared,
            read,
            later,
            sampling: out_chroma.sampling(),
        });
        self.out_sampling = out_chroma.sampling();
        self.next = 1 - i;
        self.timing.0 = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(())
    }

    /// Reads the oldest frame in flight into `f` (waiting for it); false if there is none.
    fn finish(&mut self, f: &mut Frame) -> Result<bool, String> {
        let Some(p) = self.in_flight.pop_front() else {
            return Ok(false);
        };
        let t1 = std::time::Instant::now();
        (self.to_read, self.went_in) = (None, None);
        // The HDR program's copy out of the GPU's memory (ms): counted as reading, not
        // waiting (it was in neither, and an HDR program's state said `read` 0).
        let mut hdr_read = 0.0;
        // Its HDR program, when it had one: read out as P216, or P016 when written 4:2:0, where
        // it is wanted here (`take_hdr_program`).
        if let Some(hp) = self.hdr.as_mut()
            && let Some(q) = hp.pending.pop_front_if(|q| q.index == p.index)
        {
            let is_420 = q.is_420;
            let samples = if q.read {
                let rb = &hp.readback[p.index];
                rb.wait(&self.device, p.submission.clone())?;
                let t_read = std::time::Instant::now();
                let (w, h) = p.size;
                // Y, then interleaved Cb and Cr: every row, or every other (P016).
                let n = w * h + w * if is_420 { h.div_ceil(2) } else { h };
                let mut v = (hp.last.take()).and_then(|l| l.samples).unwrap_or_default();
                v.clear();
                v.reserve(n);
                {
                    let data = rb
                        .buffer
                        .slice(..)
                        .get_mapped_range()
                        .map_err(|e| format!("GPU read back: {e}"))?;
                    // One bulk copy into it as it is (the GPU's memory read in wide loads:
                    // sample by sample it took 27 ms a 2160p program; zeroed first, 33 MB more
                    // written). P216 is little-endian, as the CPU is.
                    let k = (n * 2).min(data.len()) & !1;
                    // SAFETY: `v` has room for n samples (2n bytes); k bytes written, k/2
                    // samples set.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            data.as_ptr(),
                            v.as_mut_ptr().cast::<u8>(),
                            k,
                        );
                        v.set_len(k / 2);
                    }
                    v.resize(n, 0);
                }
                rb.buffer.unmap();
                rb.ready.store(false, Ordering::Release);
                hdr_read = t_read.elapsed().as_secs_f64() * 1000.0;
                self.reads += 1;
                Some(v)
            } else {
                None
            };
            hp.last = Some(HdrProgram {
                samples,
                picture: q.picture,
                is_420,
            });
        }
        if !p.read || p.later {
            // On the GPU only, or left to its receivers to read: done there, its sizes here
            // and no samples.
            self.device
                .poll(wgpu::PollType::Wait {
                    submission_index: p.submission.clone(),
                    timeout: Some(std::time::Duration::from_secs(2)),
                })
                .map_err(|e| format!("GPU: {e}"))?;
            f.a = None;
            f.clear_planes(p.size.0, p.size.1, p.sampling);
            if p.later {
                self.leave_to_read(&p);
            }
            self.last_out = (self.unified || p.shared).then_some(p.index);
            self.last_sampling = p.sampling;
            let t2 = std::time::Instant::now();
            (self.timing.1, self.timing.2) =
                wait_and_read((t2 - t1).as_secs_f64() * 1000.0, hdr_read, 0.0);
            return Ok(true);
        }
        self.reads += 1;
        let rb = &self.readback[p.index];
        rb.wait(&self.device, p.submission.clone())?;
        let t2 = std::time::Instant::now();
        let (w, h) = p.size;
        let (ys, cs) = Gpu::strides(w);
        let cw = Frame::chroma_width(w);
        // (A 4:2:0 frame: half the chroma rows, Cr straight after them.)
        let ch = p.sampling.chroma_height(h);
        f.a = None;
        // Sized, not cleared: at the same size nothing is filled before the copy.
        let [fy, fcb, fcr] = f.planes_sized(w, h, p.sampling);
        {
            let data = rb
                .buffer
                .slice(..)
                .get_mapped_range()
                .map_err(|e| format!("GPU read back: {e}"))?;
            let (yb, cb) = (ys * 4, cs * 4);
            // Mapped GPU memory: read with streaming loads (plain copies of it were a
            // quarter of a 2160p60 switcher's CPU).
            use idn_open_protocol::mem::copy_uncached;
            // Rows are padded to whole invocations; read in one pass where they aren't.
            let (cb0, cr0) = (ys * h * 4, (ys * h + cs * ch) * 4);
            if yb == w {
                copy_uncached(fy, &data[..w * h]);
                copy_uncached(fcb, &data[cb0..cb0 + cw * ch]);
                copy_uncached(fcr, &data[cr0..cr0 + cw * ch]);
            } else {
                for r in 0..h {
                    copy_uncached(&mut fy[r * w..(r + 1) * w], &data[r * yb..r * yb + w]);
                }
                for r in 0..ch {
                    let c0 = cb0 + r * cb;
                    copy_uncached(&mut fcb[r * cw..(r + 1) * cw], &data[c0..c0 + cw]);
                }
                for r in 0..ch {
                    let c1 = cr0 + r * cb;
                    copy_uncached(&mut fcr[r * cw..(r + 1) * cw], &data[c1..c1 + cw]);
                }
            }
        }
        rb.buffer.unmap();
        rb.ready.store(false, Ordering::Release);
        self.last_out = (self.unified || p.shared).then_some(p.index);
        self.last_sampling = p.sampling;
        let ms = |a: std::time::Instant, b: std::time::Instant| (b - a).as_secs_f64() * 1000.0;
        (self.timing.1, self.timing.2) =
            wait_and_read(ms(t1, t2), hdr_read, ms(t2, std::time::Instant::now()));
        Ok(true)
    }
}

/// A frame's wait and read (ms) as the state gives them (`gpu_ms`): `waited` from the
/// start of its read-out until its 8-bit program was there, the HDR program's copy
/// (`hdr_read`, inside `waited`) moved from waiting to reading, with the 8-bit program's
/// own copy (`read`).
fn wait_and_read(waited: f64, hdr_read: f64, read: f64) -> (f64, f64) {
    ((waited - hdr_read).max(0.0), hdr_read + read)
}

/// Whether a frame's 8-bit program is read back: not while nothing wants its samples
/// (`gpu_only`), nor for an HDR program's frame whose 16-bit pass ran (`hdr_frame`) while
/// only that picture is taken (`hdr_skips_8bit`).
fn reads_8bit(gpu_only: bool, hdr_frame: bool, hdr_skips_8bit: bool) -> bool {
    !(gpu_only || (hdr_frame && hdr_skips_8bit))
}

/// Whether an HDR program's 16-bit picture is read back: not where nothing wants its samples here
/// (`hdr_gpu_only`) and it goes out from the GPU (`there`). One that isn't there is, always: its
/// output sends something for whoever comes next.
fn reads_sixteen(hdr_gpu_only: bool, there: bool) -> bool {
    !(hdr_gpu_only && there)
}

#[cfg(test)]
mod tests;
