//! Pictures and sound between programs on one machine (`machine/2`,
//! spec/extensions/idn-extensions.md §E.26; within one program, [`crate::local`] does without
//! any connection): an output puts each picture's planes and each block of sound, as they
//! are, into rings of shared memory that its receivers on this machine read. Nothing is
//! encoded, encrypted or sent through the network stack for them; the connection carries
//! only setup and control.
//!
//! An output has a control page (the newest picture's and block's numbers, and a doorbell
//! rung after each is written) and two rings: pictures ([`PIC_SLOTS`] slots) and sound
//! ([`sound_slots`]). A slot starts with a stamp (twice the item's number, plus one while it
//! is being written) and the bytes used, then the item. A reader copies the item out and
//! checks the stamp before and after: an item written over meanwhile (the reader was too
//! slow) is dropped, never a mix of two used. A receiver's watcher waits on the doorbell
//! (a futex on Linux; elsewhere it looks every millisecond) and hands the new items' numbers
//! to the input.

use crate::picture::Depth;
use crate::shq::{Format, Fourcc, Picture, Plane, Plane16};
use idn_common::shm::{Namespace, Region};
use idn_sound::time::{ACCOUNT_BYTES, Account};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::time::Duration;

/// Picture slots: the picture being read, the next ones, and room.
pub const PIC_SLOTS: usize = 4;
/// The fewest slots of a sound ring, where [`MAX_SOUND_RING`] has room for them.
pub const AUDIO_SLOTS: usize = 64;
/// The most slots a ring has.
pub const MAX_SLOTS: usize = 1024;
/// How much sound a ring holds, as far as [`MAX_SLOTS`] do: what a receiver may be held up
/// for without losing any, as much as it keeps waiting of sound from the network.
pub const SOUND_HELD: Duration = Duration::from_millis(500);
/// The most memory a sound ring takes. (All of it counts as used on Windows, and an output
/// may have one each.) Blocks so large that [`SOUND_HELD`] of them take more have fewer slots.
pub const MAX_SOUND_RING: usize = 16 << 20;
/// With fewer slots than this each block is written over by the next but one or sooner: blocks
/// that large stay on the connection.
const LEAST_SOUND_SLOTS: usize = 2;
/// A slot's own header: the stamp and the bytes used.
const SLOT_HEAD: usize = 16;
/// A picture's description in its slot, before its planes.
pub(crate) const PIC_HEAD: usize = 112;
/// A block's description in its slot, before its channels.
const AUDIO_HEAD: usize = 32;
/// The most planes a picture has (Y, Cb, Cr, alpha).
pub const MAX_PLANES: usize = 4;
/// The largest slot made or mapped (an 8K picture with alpha, 4:4:4).
pub const MAX_SLOT_BYTES: usize = 8192 * 8192 * 4 + (1 << 20);
/// The control page's size.
const CONTROL_BYTES: usize = 4096;
/// Where the GPU slots' stamps start in the control page (`gpu/1`, §E.27), and how many
/// there may be.
const GPU_STAMP_AT: usize = 64;
const GPU_STAMPS: usize = 8;
/// A picture's header: its GPU slot plus one (0: none), its number there, and flags.
const PIC_GPU_SLOT: usize = 76;
const PIC_GPU_SEQ: usize = 80;
const PIC_FLAGS: usize = 88;
/// The planes are on the GPU only: the slot holds their sizes, not their samples.
const FLAG_GPU_ONLY: u32 = 1;
/// The source has more than 8 bits a sample; the planes are their 8-bit rounding.
const FLAG_HIGH_PRECISION: u32 = 2;
/// The 16-bit planes are in the slot too, after the metadata (a reader that wants 8 bits
/// stops before them).
const FLAG_PRECISE: u32 = 4;
/// The planes in the GPU slot have 16 bits a sample. Only while every reader that takes
/// pictures there said it takes them so ([`gpu_answer`]): others don't look at this.
const FLAG_GPU_SIXTEEN: u32 = 8;

fn invalid(m: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, m.to_owned())
}

// ---------------------------------------------------------------------------------------
// The control page and its doorbell.

/// An output's control page: the newest picture and block (their numbers) and the bell.
pub struct Control {
    region: Region,
}

impl Control {
    /// A new control page, for receivers of this account and of the trusted group's other
    /// accounts (`idn_common::shm`).
    pub fn create() -> std::io::Result<Control> {
        Ok(Control {
            region: Region::create_shared("idn-machine-c", CONTROL_BYTES)?,
        })
    }

    /// A source's control page, in namespace `ns` as its offer says (Windows).
    pub fn open(name: &str, ns: Option<Namespace>) -> std::io::Result<Control> {
        Ok(Control {
            region: Region::open_shared(name, CONTROL_BYTES, ns)?,
        })
    }

    pub fn name(&self) -> &str {
        self.region.name()
    }

    fn head(&self, at: usize) -> &AtomicU64 {
        self.region.atomic_u64(at).expect("in the control page")
    }

    fn bell(&self) -> &AtomicU32 {
        // SAFETY: 4-aligned, inside the page, living as long as the region.
        unsafe { &*(self.region.as_ptr().add(16) as *const AtomicU32) }
    }

    /// The newest picture's and block's numbers (0: none yet).
    pub fn heads(&self) -> (u64, u64) {
        (
            self.head(0).load(Ordering::Acquire),
            self.head(8).load(Ordering::Acquire),
        )
    }

    /// Picture `seq` (`sound`: block `seq`) is written: the head moves and the bell rings.
    pub fn publish(&self, sound: bool, seq: u64) {
        self.head(if sound { 8 } else { 0 })
            .store(seq, Ordering::Release);
        self.bell().fetch_add(1, Ordering::Release);
        futex_wake(self.bell());
    }

    /// GPU slot `slot`'s stamp (`gpu/1`, §E.27): twice the number of the picture in it, plus
    /// one while it is being written, as a CPU slot's.
    pub fn gpu_stamp(&self, slot: usize) -> Option<&AtomicU64> {
        (slot < GPU_STAMPS).then(|| self.head(GPU_STAMP_AT + 8 * slot))
    }

    /// Waits up to `timeout` for heads other than `seen`; the heads then.
    pub fn wait(&self, seen: (u64, u64), timeout: Duration) -> (u64, u64) {
        let bell = self.bell().load(Ordering::Acquire);
        let now = self.heads();
        if now != seen {
            return now;
        }
        futex_wait(self.bell(), bell, timeout);
        self.heads()
    }
}

#[cfg(target_os = "linux")]
fn futex_wait(word: &AtomicU32, was: u32, timeout: Duration) {
    let ts = libc::timespec {
        tv_sec: timeout.as_secs() as _,
        tv_nsec: timeout.subsec_nanos() as libc::c_long,
    };
    // SAFETY: a futex on a word of shared memory (not process-private: other programs
    // wake it); returns at once if the word changed, or on a wake or the timeout.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAIT,
            was,
            &ts as *const libc::timespec,
            std::ptr::null::<u32>(),
            0,
        );
    }
}

#[cfg(target_os = "linux")]
fn futex_wake(word: &AtomicU32) {
    // SAFETY: as above.
    unsafe {
        libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAKE, i32::MAX);
    }
}

/// Elsewhere: a look at the word, every millisecond at first and less often the longer
/// it stays unchanged ([`idle_step`]); each call starts at 1 ms again, so a reader that
/// was just woken stays quick. Windows' WaitOnAddress works within one process only; a
/// named event rung by the writer would let the reader sleep until rung.
#[cfg(not(target_os = "linux"))]
fn futex_wait(word: &AtomicU32, was: u32, timeout: Duration) {
    let start = std::time::Instant::now();
    let end = start + timeout;
    loop {
        let now = std::time::Instant::now();
        if word.load(Ordering::Acquire) != was || now >= end {
            return;
        }
        std::thread::sleep(idle_step(now - start).min(end - now));
    }
}

/// How long the polling wait sleeps after the word has stayed unchanged for `idle`: 1 ms
/// for the first 50 ms (longer than a picture's interval down to 20 fps, so a picture-only
/// ring isn't held back), then 2 ms, and 4 ms after 200 ms of quiet.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn idle_step(idle: Duration) -> Duration {
    let ms = Duration::from_millis;
    if idle < ms(50) {
        ms(1)
    } else if idle < ms(200) {
        ms(2)
    } else {
        ms(4)
    }
}

#[cfg(not(target_os = "linux"))]
fn futex_wake(_word: &AtomicU32) {}

// ---------------------------------------------------------------------------------------
// Rings of stamped slots.

/// The size of a slot for items of `need` bytes: an eighth more, in whole pages.
fn slot_bytes_for(need: usize) -> usize {
    (need + need / 8 + SLOT_HEAD)
        .clamp(4096, MAX_SLOT_BYTES)
        .next_multiple_of(4096)
}

/// A ring of `slots` slots of `slot_bytes` each.
pub struct Ring {
    region: Region,
    slot_bytes: usize,
    slots: usize,
}

impl Ring {
    /// A new ring whose slots hold `need` bytes, with an eighth more room; for receivers of
    /// this account and of the trusted group's other accounts.
    pub fn create(prefix: &str, need: usize, slots: usize) -> std::io::Result<Ring> {
        Self::with_slots(prefix, slot_bytes_for(need), slots)
    }

    /// The same with slots of `slot_bytes`, their header in it ([`sound_ring`]).
    pub(crate) fn with_slots(
        prefix: &str,
        slot_bytes: usize,
        slots: usize,
    ) -> std::io::Result<Ring> {
        Ok(Ring {
            region: Region::create_shared(prefix, slot_bytes * slots)?,
            slot_bytes,
            slots,
        })
    }

    /// A source's ring, in namespace `ns` as its offer says (Windows).
    pub fn open(
        name: &str,
        slot_bytes: usize,
        slots: usize,
        ns: Option<Namespace>,
    ) -> std::io::Result<Ring> {
        if !(4096..=MAX_SLOT_BYTES).contains(&slot_bytes)
            || !slot_bytes.is_multiple_of(4096)
            || !(1..=MAX_SLOTS).contains(&slots)
        {
            return Err(invalid("a ring's slots"));
        }
        Ok(Ring {
            region: Region::open_shared(name, slot_bytes * slots, ns)?,
            slot_bytes,
            slots,
        })
    }

    pub fn name(&self) -> &str {
        self.region.name()
    }

    pub fn slot_bytes(&self) -> usize {
        self.slot_bytes
    }

    /// How many slots it has.
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// The ring's mapping: where it is in this process, and its length.
    #[cfg(feature = "gpu")]
    pub(crate) fn memory(&self) -> (*mut u8, usize) {
        (self.region.as_ptr(), self.region.len())
    }

    /// Whether `need` bytes fit in a slot.
    pub fn fits(&self, need: usize) -> bool {
        need.saturating_add(SLOT_HEAD) <= self.slot_bytes
    }

    fn base(&self, seq: u64) -> usize {
        (seq as usize % self.slots) * self.slot_bytes
    }

    /// Writes item `seq` from `parts` (one after another); false if it doesn't fit.
    fn write(&self, seq: u64, parts: &[&[u8]]) -> bool {
        let used: usize = parts.iter().map(|p| p.len()).sum();
        self.write_with(seq, used, |slot| {
            let mut at = 0;
            for p in parts {
                slot[at..at + p.len()].copy_from_slice(p);
                at += p.len();
            }
            true
        })
    }

    /// Writes item `seq`, `used` bytes, as `fill` writes them into its slot; one `fill`
    /// says it couldn't write is left unreadable (its stamp odd).
    fn write_with(&self, seq: u64, used: usize, fill: impl FnOnce(&mut [u8]) -> bool) -> bool {
        let base = self.base(seq);
        if !self.fits(used) || base + SLOT_HEAD + used > self.region.len() {
            return false;
        }
        let Some(stamp) = self.region.atomic_u64(base) else {
            return false;
        };
        stamp.store(seq * 2 + 1, Ordering::Relaxed);
        // The odd stamp seen before any of the item's bytes (on every CPU, ARM too).
        fence(Ordering::Release);
        self.region.write(base + 8, &(used as u64).to_le_bytes());
        // SAFETY: the slot is within the mapping (`fits`), and while its stamp is odd no
        // reader takes what it holds.
        let slot = unsafe {
            std::slice::from_raw_parts_mut(self.region.as_ptr().add(base + SLOT_HEAD), used)
        };
        if !fill(slot) {
            return false;
        }
        stamp.store(seq * 2, Ordering::Release);
        true
    }

    /// Item `seq`, as `read` makes it from (the region, where it starts, its length); `None`
    /// if it is gone, being written, or `read` says no.
    fn read<T>(
        &self,
        seq: u64,
        read: impl FnOnce(&Region, usize, usize) -> Option<T>,
    ) -> Option<T> {
        let base = self.base(seq);
        let stamp = self.region.atomic_u64(base)?;
        if stamp.load(Ordering::Acquire) != seq * 2 {
            return None;
        }
        let mut len = [0u8; 8];
        self.region.read(base + 8, &mut len);
        let used = u64::from_le_bytes(len) as usize;
        if !self.fits(used) {
            return None;
        }
        let item = read(&self.region, base + SLOT_HEAD, used)?;
        // Written over while copied: dropped. (The copy done before the stamp is looked
        // at again.)
        fence(Ordering::Acquire);
        (stamp.load(Ordering::Relaxed) == seq * 2).then_some(item)
    }
}

// ---------------------------------------------------------------------------------------
// Pictures.

/// What a picture's slot holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Shared {
    pub fourcc: Fourcc,
    pub width: usize,
    pub height: usize,
    pub frame_rate: (u32, u32),
    pub timecode: i64,
    pub timestamp: i64,
    /// The planes; with [`gpu_only`](Self::gpu_only), their sizes with no samples.
    pub planes: Vec<Plane>,
    /// The same picture above 8 bits (P216 convention), when the slot has it and the
    /// reader asked for it.
    pub precise: Option<Vec<Plane16>>,
    /// The source has more than 8 bits a sample, whether or not `precise` is here.
    pub high_precision: bool,
    pub metadata: Option<String>,
    /// The picture is in the output's GPU ring too (§E.27): (slot, number there).
    pub gpu: Option<(u32, u64)>,
    /// What its samples are kept in there ([`Depth::Eight`] when it isn't there).
    pub gpu_depth: Depth,
    /// Only there: the planes here are empty.
    pub gpu_only: bool,
}

/// A picture to put in a ring, borrowed from the output's frame.
#[derive(Clone, Copy)]
pub struct Parts<'a> {
    pub fourcc: Fourcc,
    pub width: usize,
    pub height: usize,
    pub frame_rate: (u32, u32),
    pub timecode: i64,
    pub timestamp: i64,
    pub planes: &'a [Plane],
    /// The same picture above 8 bits, to go in beside `planes` (left out unless its planes
    /// have the same sizes).
    pub precise: Option<&'a [Plane16]>,
    /// The source has more than 8 bits a sample, whether or not `precise` goes in.
    pub high_precision: bool,
    pub metadata: Option<&'a str>,
    /// In the output's GPU ring too: (slot, number there).
    pub gpu: Option<(u32, u64)>,
    /// What its samples are kept in there.
    pub gpu_depth: Depth,
    /// Leave the planes' samples out (every reader takes the GPU's).
    pub gpu_only: bool,
}

/// The bytes a picture takes in a slot.
pub fn picture_bytes(planes: &[Plane], metadata: Option<&str>) -> usize {
    PIC_HEAD + planes.iter().map(|p| p.data.len()).sum::<usize>() + metadata.map_or(0, str::len)
}

/// The bytes a picture's 16-bit planes take in a slot, beside [`picture_bytes`].
pub fn precise_bytes(precise: &[Plane16]) -> usize {
    precise.iter().map(|p| p.data.len() * 2).sum()
}

/// Whether a ring can be made for pictures of `need` bytes.
pub(crate) fn slot_can_hold(need: usize) -> bool {
    need.saturating_add(SLOT_HEAD) <= MAX_SLOT_BYTES
}

/// The 16-bit planes that go in the slot with `s`: those of the same sizes as its 8-bit
/// ones, with the samples here.
fn precise_of<'a>(s: &Parts<'a>) -> Option<&'a [Plane16]> {
    s.precise.filter(|v| {
        !(s.gpu_only && s.gpu.is_some())
            && v.len() == s.planes.len()
            && v.iter().zip(s.planes).all(|(a, b)| {
                (a.width, a.height) == (b.width, b.height) && a.data.len() == a.width * a.height
            })
    })
}

/// Writes picture `seq`; false if it doesn't fit or has too many planes.
pub fn put_picture(ring: &Ring, seq: u64, s: &Parts) -> bool {
    let Some(h) = pic_header(s) else {
        return false;
    };
    let meta = s.metadata.unwrap_or("");
    let mut parts: Vec<&[u8]> = vec![&h];
    if !(s.gpu_only && s.gpu.is_some()) {
        parts.extend(s.planes.iter().map(|p| p.data.as_slice()));
    }
    parts.push(meta.as_bytes());
    if let Some(v) = precise_of(s) {
        parts.extend(v.iter().map(|p| u16_bytes(&p.data)));
    }
    ring.write(seq, &parts)
}

/// Writes a picture's planes into the places given (Y, Cb, Cr, each plane's rows packed);
/// says whether it wrote them.
pub type PlaneFill<'a> = dyn FnMut(&mut [&mut [u8]]) -> bool + 'a;

/// As [`put_picture`], `s`'s planes having their sizes only: `fill` writes their samples
/// straight into the slot, each plane's rows packed (from memory the GPU wrote, with no
/// copy in between); its 16-bit planes aren't written. False if it doesn't fit, or `fill`
/// says it couldn't.
pub fn put_picture_filled(
    ring: &Ring,
    seq: u64,
    s: &Parts,
    fill: impl FnOnce(&mut [&mut [u8]]) -> bool,
) -> bool {
    let Some(h) = pic_header(&Parts {
        gpu_only: false,
        precise: None,
        ..*s
    }) else {
        return false;
    };
    let meta = s.metadata.unwrap_or("");
    let lens: Vec<usize> = s.planes.iter().map(|p| p.width * p.height).collect();
    let used = PIC_HEAD + lens.iter().sum::<usize>() + meta.len();
    ring.write_with(seq, used, |slot| {
        let (head, mut rest) = slot.split_at_mut(PIC_HEAD);
        head.copy_from_slice(&h);
        let mut planes = Vec::with_capacity(lens.len());
        for &len in &lens {
            let (p, r) = rest.split_at_mut(len);
            planes.push(p);
            rest = r;
        }
        let ok = fill(&mut planes);
        rest.copy_from_slice(meta.as_bytes());
        ok
    })
}

/// A picture's header as a ring has it; `None` with too many planes.
fn pic_header(s: &Parts) -> Option<Vec<u8>> {
    if s.planes.len() > MAX_PLANES {
        return None;
    }
    let meta = s.metadata.unwrap_or("");
    let mut h = Vec::with_capacity(PIC_HEAD);
    h.extend_from_slice(&s.fourcc.bytes());
    for v in [
        s.width as u32,
        s.height as u32,
        s.frame_rate.0,
        s.frame_rate.1,
        s.planes.len() as u32,
        meta.len() as u32,
    ] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&s.timecode.to_le_bytes());
    h.extend_from_slice(&s.timestamp.to_le_bytes());
    for p in s.planes {
        h.extend_from_slice(&(p.width as u32).to_le_bytes());
        h.extend_from_slice(&(p.height as u32).to_le_bytes());
    }
    h.resize(PIC_HEAD, 0);
    let gpu_only = s.gpu_only && s.gpu.is_some();
    if let Some((slot, seq)) = s.gpu {
        h[PIC_GPU_SLOT..PIC_GPU_SLOT + 4].copy_from_slice(&(slot + 1).to_le_bytes());
        h[PIC_GPU_SEQ..PIC_GPU_SEQ + 8].copy_from_slice(&seq.to_le_bytes());
    }
    let mut flags = 0;
    for (on, flag) in [
        (gpu_only, FLAG_GPU_ONLY),
        (s.high_precision, FLAG_HIGH_PRECISION),
        (precise_of(s).is_some(), FLAG_PRECISE),
        (
            s.gpu.is_some() && s.gpu_depth == Depth::Sixteen,
            FLAG_GPU_SIXTEEN,
        ),
    ] {
        if on {
            flags |= flag;
        }
    }
    h[PIC_FLAGS..PIC_FLAGS + 4].copy_from_slice(&flags.to_le_bytes());
    Some(h)
}

/// A picture's header in a ring, its planes' sizes checked.
struct PicHead {
    fourcc: Fourcc,
    width: usize,
    height: usize,
    frame_rate: (u32, u32),
    meta_len: usize,
    timecode: i64,
    timestamp: i64,
    gpu: Option<(u32, u64)>,
    gpu_depth: Depth,
    gpu_only: bool,
    high_precision: bool,
    /// The 16-bit planes are in the slot, after the metadata.
    has_precise: bool,
    sizes: Vec<(usize, usize)>,
}

/// The widest and tallest picture a ring's header may describe.
const MAX_PIC_SIDE: usize = 16384;

fn pic_head(r: &Region, at: usize, used: usize) -> Option<PicHead> {
    if used < PIC_HEAD {
        return None;
    }
    let mut h = vec![0u8; PIC_HEAD];
    r.read(at, &mut h);
    let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    let i64_at = |i: usize| i64::from_le_bytes(h[i..i + 8].try_into().unwrap());
    let fourcc = Fourcc::from_bytes(h[0..4].try_into().unwrap())?;
    let (width, height) = (u32_at(4) as usize, u32_at(8) as usize);
    let (n, meta_len) = (u32_at(20) as usize, u32_at(24) as usize);
    let gpu = match u32_at(PIC_GPU_SLOT) {
        0 => None,
        k => Some((
            k - 1,
            u64::from_le_bytes(h[PIC_GPU_SEQ..PIC_GPU_SEQ + 8].try_into().unwrap()),
        )),
    };
    // Exactly the planes the layout has, each its size: a picture with planes missing, or
    // chroma not subsampled as its fourcc says, would be decoded and shown wrongly, or
    // make a receiver index past a plane.
    if width > MAX_PIC_SIDE || height > MAX_PIC_SIDE {
        return None;
    }
    let sizes = fourcc.plane_sizes(width, height);
    if n != sizes.len() {
        return None;
    }
    for (k, &want) in sizes.iter().enumerate() {
        if (u32_at(44 + 8 * k) as usize, u32_at(48 + 8 * k) as usize) != want {
            return None;
        }
    }
    Some(PicHead {
        fourcc,
        width,
        height,
        frame_rate: (u32_at(12), u32_at(16)),
        meta_len,
        timecode: i64_at(28),
        timestamp: i64_at(36),
        gpu,
        gpu_depth: if gpu.is_some() && u32_at(PIC_FLAGS) & FLAG_GPU_SIXTEEN != 0 {
            Depth::Sixteen
        } else {
            Depth::Eight
        },
        gpu_only: gpu.is_some() && u32_at(PIC_FLAGS) & FLAG_GPU_ONLY != 0,
        high_precision: u32_at(PIC_FLAGS) & FLAG_HIGH_PRECISION != 0,
        has_precise: u32_at(PIC_FLAGS) & FLAG_PRECISE != 0,
        sizes,
    })
}

impl PicHead {
    /// The picture, its planes `planes` and its metadata at `p` (`end` the slot's used
    /// end), with the 16-bit planes after it if `precise` asks for them and they are there.
    fn picture(
        self,
        r: &Region,
        planes: Vec<Plane>,
        p: usize,
        end: usize,
        precise: bool,
    ) -> Option<Shared> {
        if p + self.meta_len > end {
            return None;
        }
        let precise = if precise && self.has_precise {
            Some(self.precise_planes(r, p + self.meta_len, end)?)
        } else {
            None
        };
        let metadata = (self.meta_len > 0).then(|| {
            let mut m = vec![0u8; self.meta_len];
            r.read(p, &mut m);
            String::from_utf8_lossy(&m).into_owned()
        });
        Some(Shared {
            fourcc: self.fourcc,
            width: self.width,
            height: self.height,
            frame_rate: self.frame_rate,
            timecode: self.timecode,
            timestamp: self.timestamp,
            planes,
            precise,
            high_precision: self.high_precision,
            metadata,
            gpu: self.gpu,
            gpu_depth: self.gpu_depth,
            gpu_only: self.gpu_only,
        })
    }

    /// The 16-bit planes, from `p` on.
    fn precise_planes(&self, r: &Region, mut p: usize, end: usize) -> Option<Vec<Plane16>> {
        let mut out = Vec::with_capacity(self.sizes.len());
        for &(width, height) in &self.sizes {
            let len = width * height;
            if p + len * 2 > end {
                return None;
            }
            // (Every sample read over, as in `get_picture`.)
            let mut data = Plane16::buffer(len);
            // SAFETY: `len` u16s' room, any bytes being a valid u16.
            let bytes =
                unsafe { std::slice::from_raw_parts_mut(data.as_mut_ptr() as *mut u8, len * 2) };
            r.read(p, bytes);
            p += len * 2;
            out.push(Plane16 {
                width,
                height,
                data,
            });
        }
        Some(out)
    }

    /// The bytes of its 8-bit planes.
    #[cfg(feature = "gpu")]
    fn samples(&self) -> usize {
        self.sizes.iter().map(|&(w, h)| w * h).sum()
    }

    fn empty_planes(&self) -> Vec<Plane> {
        self.sizes
            .iter()
            .map(|&(width, height)| Plane {
                width,
                height,
                data: Vec::new(),
            })
            .collect()
    }
}

/// Picture `seq` from its ring, with its 16-bit planes if `precise` asks for them and they
/// are there.
pub fn get_picture(ring: &Ring, seq: u64, precise: bool) -> Option<Shared> {
    ring.read(seq, |r, at, used| {
        let head = pic_head(r, at, used)?;
        let end = at + used;
        let mut p = at + PIC_HEAD;
        if head.gpu_only {
            let planes = head.empty_planes();
            return head.picture(r, planes, p, end, precise);
        }
        let mut planes = Vec::with_capacity(head.sizes.len());
        for &(pw, ph) in &head.sizes {
            let len = pw * ph;
            if p + len > end {
                return None;
            }
            // Copied straight into memory pictures hand back (not zeroed, not fresh pages:
            // a 1080p picture's 4 MB each time otherwise).
            let mut data = Plane::buffer(len);
            r.read(p, &mut data);
            p += len;
            planes.push(Plane {
                width: pw,
                height: ph,
                data,
            });
        }
        head.picture(r, planes, p, end, precise)
    })
}

/// Picture `seq` without its samples, when the source has it in its GPU ring too (§E.27):
/// what is needed to take it from there. `None`: it isn't in that ring, is gone, or
/// `precise` asks for 16 bits and only its planes here have them. (Its samples were copied into memory first,
/// every time, and thrown away once the GPU had copied it.)
#[cfg(feature = "gpu")]
pub(crate) fn get_picture_in_gpu_ring(ring: &Ring, seq: u64, precise: bool) -> Option<Shared> {
    ring.read(seq, |r, at, used| {
        let head = pic_head(r, at, used)?;
        let only_here = head.has_precise && head.gpu_depth == Depth::Eight;
        if head.gpu.is_none() || (precise && only_here) {
            return None;
        }
        let samples = if head.gpu_only { 0 } else { head.samples() };
        let planes = head.empty_planes();
        head.picture(r, planes, at + PIC_HEAD + samples, at + used, false)
    })
}

/// Picture `seq` from its ring for an input that draws on the GPU: its planes copied from
/// the ring straight into the GPU's staging memory (`up`), the picture's planes then
/// empty, with no copy in this process's memory first. A picture the source has in its GPU
/// ring too (§E.27) is taken from there first ([`get_picture_in_gpu_ring`]); from here when
/// that failed. One in the GPU ring only, or with 16-bit planes when `precise` asks for
/// them, comes as [`get_picture`] has it, with no upload.
#[cfg(feature = "gpu")]
pub(crate) fn get_picture_gpu(
    ring: &Ring,
    seq: u64,
    up: &mut crate::gpu::Uploads,
    host: Option<&wgpu::Buffer>,
    precise: bool,
) -> Option<(Shared, Option<crate::gpu::GpuPicture>)> {
    ring.read(seq, |r, at, used| {
        let head = pic_head(r, at, used)?;
        let end = at + used;
        let mut p = at + PIC_HEAD;
        if head.gpu_only || (precise && head.has_precise) {
            return None;
        }
        let planes_end = head.samples() + p;
        if planes_end > end || end > r.len() {
            return None;
        }
        // The ring imported as a GPU buffer (S2): the GPU copies the planes out of it
        // (rows of whole words, within what was imported); the stamp is looked at again
        // after, as for any read.
        if let Some(host) = host {
            let mut at = p;
            let from: Vec<crate::gpu::PlaneAt> = head
                .sizes
                .iter()
                .map(|&(w, h)| {
                    let pl = crate::gpu::PlaneAt {
                        offset: at as u64,
                        row_bytes: w as u32,
                        width: w as u32,
                        height: h as u32,
                    };
                    at += w * h;
                    pl
                })
                .collect();
            let fits = from.iter().all(|pl| {
                pl.offset % 4 == 0
                    && pl.row_bytes % 4 == 0
                    && pl.offset + pl.row_bytes as u64 * pl.height as u64 <= host.size()
            });
            if fits && let Some(g) = up.copy_host(host, &from) {
                let planes = head.empty_planes();
                return Some((head.picture(r, planes, at, end, false)?, Some(g)));
            }
        }
        let sizes: Vec<(u32, u32)> = head
            .sizes
            .iter()
            .map(|&(w, h)| (w as u32, h as u32))
            .collect();
        let g = up.upload(&sizes, |view, at_gpu| {
            let dst = view.as_raw_element_ptr().as_ptr();
            for (&(pw, ph), d) in head.sizes.iter().zip(at_gpu) {
                let row = d.row_bytes as usize;
                // SAFETY: the plane is within the region (checked above) and within the
                // staging memory (`slot_layout`'s sizes); the two don't overlap.
                unsafe {
                    let src = r.as_ptr().add(p);
                    let dst = dst.add(d.offset as usize);
                    if row == pw {
                        std::ptr::copy_nonoverlapping(src, dst, pw * ph);
                    } else {
                        for y in 0..ph {
                            std::ptr::copy_nonoverlapping(src.add(y * pw), dst.add(y * row), pw);
                        }
                    }
                }
                p += pw * ph;
            }
            true
        })?;
        let planes = head.empty_planes();
        Some((head.picture(r, planes, p, end, false)?, Some(g)))
    })
    .or_else(|| get_picture(ring, seq, precise).map(|s| (s, None)))
}

impl Shared {
    /// Borrowed, to put in a ring.
    pub fn parts(&self) -> Parts<'_> {
        Parts {
            fourcc: self.fourcc,
            width: self.width,
            height: self.height,
            frame_rate: self.frame_rate,
            timecode: self.timecode,
            timestamp: self.timestamp,
            planes: &self.planes,
            precise: self.precise.as_deref(),
            high_precision: self.high_precision,
            metadata: self.metadata.as_deref(),
            gpu: self.gpu,
            gpu_depth: self.gpu_depth,
            gpu_only: self.gpu_only,
        }
    }

    /// The video header a connection would have carried with it.
    pub fn header(&self) -> crate::media::VideoHeader {
        crate::media::VideoHeader {
            fourcc: self.fourcc.bytes(),
            width: self.width as u32,
            height: self.height as u32,
            frame_rate_n: self.frame_rate.0,
            frame_rate_d: self.frame_rate.1,
            aspect_ratio: self.width as f32 / self.height.max(1) as f32,
            field_id: 0,
            stream: 1,
            timecode: self.timecode,
            timestamp: self.timestamp,
            metadata: self.metadata.clone(),
        }
    }

    /// As a decoded picture.
    pub fn picture(self) -> Picture {
        Picture {
            fourcc: self.fourcc,
            width: self.width,
            height: self.height,
            format: Format::New,
            quality: 100,
            short_dc: false,
            high_precision: self.high_precision,
            planes: self.planes,
            precise: self.precise,
            coefficients: None,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Sound.

/// A block of sound in a slot: float, every channel the source has.
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    pub sample_rate: u32,
    pub timecode: i64,
    pub timestamp: i64,
    pub channels: Vec<Vec<f32>>,
    pub metadata: Option<String>,
    /// Where it lies on the sample timeline, when the source says so.
    pub account: Option<Account>,
}

/// The slots of a ring for blocks of `samples` samples a channel: [`SOUND_HELD`] of them,
/// [`AUDIO_SLOTS`] to [`MAX_SLOTS`]. A power of two, so that blocks a little shorter need no
/// other ring.
pub fn sound_slots(samples: usize, sample_rate: u32) -> usize {
    let held = SOUND_HELD.as_millis() as u64 * u64::from(sample_rate) / 1000;
    let blocks = held.div_ceil(samples.max(1) as u64);
    let slots = blocks.clamp(AUDIO_SLOTS as u64, MAX_SLOTS as u64);
    slots.next_power_of_two() as usize
}

/// The sound ring for blocks of `need` bytes ([`sound_bytes`]) and `samples` samples a channel:
/// the bytes of a slot and the slots, [`sound_slots`] or as many as [`MAX_SOUND_RING`] has room
/// for. `None`: too large for any.
pub(crate) fn sound_ring(need: usize, samples: usize, sample_rate: u32) -> Option<(usize, usize)> {
    let slot_bytes = slot_bytes_for(need);
    let most = MAX_SOUND_RING / slot_bytes;
    let slots = sound_slots(samples, sample_rate).min(most);
    (slots >= LEAST_SOUND_SLOTS).then_some((slot_bytes, slots))
}

/// The bytes a block takes in a slot; `account`: with one.
pub fn sound_bytes<C: AsRef<[f32]>>(
    channels: &[C],
    metadata: Option<&str>,
    account: bool,
) -> usize {
    AUDIO_HEAD
        + channels.iter().map(|c| c.as_ref().len() * 4).sum::<usize>()
        + metadata.map_or(0, str::len)
        + if account { ACCOUNT_BYTES } else { 0 }
}

fn u16_bytes(c: &[u16]) -> &[u8] {
    // SAFETY: as for `f32_bytes`.
    unsafe { std::slice::from_raw_parts(c.as_ptr() as *const u8, c.len() * 2) }
}

fn f32_bytes(c: &[f32]) -> &[u8] {
    // SAFETY: f32s as their bytes (the machine's own order: both ends are this machine).
    unsafe { std::slice::from_raw_parts(c.as_ptr() as *const u8, c.len() * 4) }
}

/// Writes block `seq`; false if it doesn't fit or its channels differ in length. The account
/// goes last, after the metadata: the slot's count of bytes used says whether it is there.
#[allow(clippy::too_many_arguments)] // the block's parts; a struct would have to borrow them all
pub fn put_sound<C: AsRef<[f32]>>(
    ring: &Ring,
    seq: u64,
    sample_rate: u32,
    timecode: i64,
    timestamp: i64,
    channels: &[C],
    metadata: Option<&str>,
    account: Option<&Account>,
) -> bool {
    let samples = channels.first().map_or(0, |c| c.as_ref().len());
    if channels.is_empty()
        || channels.len() > 256
        || channels.iter().any(|c| c.as_ref().len() != samples)
    {
        return false;
    }
    let meta = metadata.unwrap_or("");
    let mut h = Vec::with_capacity(AUDIO_HEAD);
    for v in [
        sample_rate,
        channels.len() as u32,
        samples as u32,
        meta.len() as u32,
    ] {
        h.extend_from_slice(&v.to_le_bytes());
    }
    h.extend_from_slice(&timecode.to_le_bytes());
    h.extend_from_slice(&timestamp.to_le_bytes());
    let account = account.map(Account::to_bytes);
    let mut parts: Vec<&[u8]> = vec![&h];
    parts.extend(channels.iter().map(|c| f32_bytes(c.as_ref())));
    parts.push(meta.as_bytes());
    if let Some(a) = &account {
        parts.push(a);
    }
    ring.write(seq, &parts)
}

/// Block `seq` from its ring.
pub fn get_sound(ring: &Ring, seq: u64) -> Option<Sound> {
    get_sound_in(ring, seq, None)
}

/// [`get_sound`] into `pool`'s buffers (an input's: none made per block).
pub fn get_sound_in(
    ring: &Ring,
    seq: u64,
    pool: Option<&crate::samples::SamplePool>,
) -> Option<Sound> {
    ring.read(seq, |r, at, used| {
        if used < AUDIO_HEAD {
            return None;
        }
        let mut h = [0u8; AUDIO_HEAD];
        r.read(at, &mut h);
        let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        let i64_at = |i: usize| i64::from_le_bytes(h[i..i + 8].try_into().unwrap());
        let (sample_rate, n, samples, meta_len) = (
            u32_at(0),
            u32_at(4) as usize,
            u32_at(8) as usize,
            u32_at(12) as usize,
        );
        // (Checked sizes, and a rate a receiver can take: a ring is another program's
        // memory.)
        let size = n
            .checked_mul(samples)
            .and_then(|x| x.checked_mul(4))
            .and_then(|x| x.checked_add(AUDIO_HEAD))
            .and_then(|x| x.checked_add(meta_len))
            .filter(|&s| s <= used)?;
        if n == 0 || n > 256 || !crate::media::AUDIO_RATES.contains(&sample_rate) {
            return None;
        }
        let mut p = at + AUDIO_HEAD;
        let mut channels = Vec::with_capacity(n);
        for _ in 0..n {
            // (Every sample read over below.)
            let mut c = match pool {
                Some(p) => p.take(samples),
                None => vec![0f32; samples],
            };
            // SAFETY: `samples` f32s' room.
            let bytes =
                unsafe { std::slice::from_raw_parts_mut(c.as_mut_ptr() as *mut u8, samples * 4) };
            r.read(p, bytes);
            p += samples * 4;
            channels.push(c);
        }
        let metadata = (meta_len > 0).then(|| {
            let mut m = vec![0u8; meta_len];
            r.read(p, &mut m);
            String::from_utf8_lossy(&m).into_owned()
        });
        // Exactly its bytes after everything else: the account.
        let account = (used - size == ACCOUNT_BYTES)
            .then(|| {
                let mut a = [0u8; ACCOUNT_BYTES];
                r.read(p + meta_len, &mut a);
                Account::from_bytes(&a)
            })
            .flatten();
        Some(Sound {
            sample_rate,
            timecode: i64_at(16),
            timestamp: i64_at(24),
            channels,
            metadata,
            account,
        })
    })
}

// ---------------------------------------------------------------------------------------
// The offer, and where receivers are.

/// An output's rings as offered to a receiver on this machine (a control message), with
/// the namespace their names are in on Windows (`ns`).
pub fn offer_xml(
    generation: u64,
    control: &Control,
    pic: Option<&Ring>,
    sound: Option<&Ring>,
    gpu: &str,
) -> String {
    let mut x = format!(
        r#"<x_idn_machine gen="{generation}" control="{}""#,
        control.name()
    );
    if let Some(ns) = control.region.namespace() {
        x += &format!(r#" ns="{}""#, ns.as_attr());
    }
    if let Some(r) = pic {
        x += &format!(r#" ring="{}" slot_bytes="{}""#, r.name(), r.slot_bytes());
    }
    if let Some(r) = sound {
        x += &format!(
            r#" audio_ring="{}" audio_slot_bytes="{}" audio_slots="{}""#,
            r.name(),
            r.slot_bytes(),
            r.slots()
        );
    }
    x + gpu + "/>"
}

/// What the GPU slots an offer or its answer (`e`) speaks of may hold (`gpu_bits`, beside
/// `gpu`): 16 bits a sample when it says `16`; not said, or anything else, 8.
pub(crate) fn gpu_depth(e: &crate::control::Element) -> Depth {
    if e.attr("gpu").is_some() && e.attr("gpu_bits") == Some("16") {
        Depth::Sixteen
    } else {
        Depth::Eight
    }
}

/// What a receiver's answer to `offer` says of the GPU slots: nothing unless it `opened`
/// them, and that it takes 16 bits a sample there when the offer has them and it wants more
/// than 8 (`precise`). A source keeps 8 bits there for a receiver that doesn't say so.
pub(crate) fn gpu_answer(
    offer: &crate::control::Element,
    opened: bool,
    precise: bool,
) -> &'static str {
    match (opened, gpu_depth(offer)) {
        (false, _) => "",
        (true, Depth::Sixteen) if precise => r#" gpu="1" gpu_bits="16""#,
        (true, _) => r#" gpu="1""#,
    }
}

/// Whether `ip` is this machine: loopback, or one of its own addresses.
pub fn is_this_machine(ip: std::net::IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let own = |v4: std::net::Ipv4Addr| {
        v4.is_loopback() || idn_common::net::links().iter().any(|l| l.addr == v4)
    };
    match ip {
        std::net::IpAddr::V4(v4) => own(v4),
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().is_some_and(own),
    }
}

#[cfg(test)]
mod tests;
