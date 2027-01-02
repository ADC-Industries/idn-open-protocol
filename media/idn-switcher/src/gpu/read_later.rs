//! The program read back off the frame clock: a frame that only receivers want in memory is
//! handed to them where the GPU wrote it, and the thread of the first one that takes it reads
//! it, straight into this machine's shared memory where nothing else wants it. Memory the GPU
//! wrote is slow to read (a 2160p program took longer than a frame), and the frame clock did it.
//!
//! The buffer goes with the frame, and the compositor goes on with another ([`Places`]). There
//! are a few of them: once they are all out, the oldest frame nobody has begun to read is
//! taken back for the newest one, and its receivers pass it over.

use super::*;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, Weak};

/// The most frames out at once unless it is set: one being read, one that waits behind it in
/// each of two receivers' queues, and the newest.
const OUT: usize = 4;

/// [`OUT`], or `IDN_SWITCHER_READ_KEPT`'s (1 to 16).
pub(super) fn out_most() -> usize {
    out_from(idn_common::switches::value("IDN_SWITCHER_READ_KEPT").as_deref())
}

fn out_from(set: Option<&str>) -> usize {
    set.and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(OUT, |n| n.clamp(1, 16))
}

/// The places (`P`: buffers) frames are handed out in.
pub(super) struct Places<P> {
    most: usize,
    kept: Mutex<Kept<P>>,
    /// Frames read, and how long the last one took, µs.
    reads: AtomicU64,
    last_us: AtomicU64,
}

struct Kept<P> {
    /// Places that came back.
    free: Vec<P>,
    /// Which size they are for: one handed out before it changed doesn't come back.
    of: u64,
    /// Those out, the oldest first, and how many.
    out: VecDeque<Weak<Lent<P>>>,
    count: usize,
}

/// A place handed out, until it is given up or taken back.
pub(super) struct Lent<P> {
    /// Locked while it is read.
    place: Mutex<Option<P>>,
    gone: AtomicBool,
    of: u64,
    from: Arc<Places<P>>,
}

impl<P> Places<P> {
    pub(super) fn new(most: usize) -> Arc<Places<P>> {
        Arc::new(Places {
            most: most.max(1),
            kept: Mutex::new(Kept {
                free: Vec::new(),
                of: 0,
                out: VecDeque::new(),
                count: 0,
            }),
            reads: AtomicU64::new(0),
            last_us: AtomicU64::new(0),
        })
    }

    /// Places of another size from now on: those there are let go, those out as they come back.
    pub(super) fn another_size(&self) {
        let _old = {
            let mut k = self.kept.lock_ok();
            k.of += 1;
            (k.count, k.out) = (0, VecDeque::new());
            std::mem::take(&mut k.free)
        };
    }

    /// `place`, with a frame in it, handed out, and another one to go on with: one that came
    /// back, a new one (`make`) while fewer than the most are out, else the oldest one's that
    /// isn't being read. With every one being read `place` itself is kept, and the frame is
    /// gone from the start.
    pub(super) fn lend(self: &Arc<Self>, place: P, make: impl FnOnce() -> P) -> (Arc<Lent<P>>, P) {
        let (free, more, of, out) = {
            let mut k = self.kept.lock_ok();
            k.out.retain(|l| l.strong_count() > 0);
            let free = k.free.pop();
            let more = k.count < self.most;
            // (Those still held, looked at below: the last holder of one lets it go there,
            // which takes this lock.)
            let out: Vec<_> = match free.is_none() && !more {
                true => k.out.iter().filter_map(Weak::upgrade).collect(),
                false => Vec::new(),
            };
            (free, more, k.of, out)
        };
        let next = match free {
            Some(p) => Some(p),
            None if more => Some(make()),
            None => out.iter().find_map(|l| l.take_back()),
        };
        drop(out);
        let lent = |place, gone| {
            Arc::new(Lent {
                place: Mutex::new(place),
                gone: AtomicBool::new(gone),
                of,
                from: self.clone(),
            })
        };
        let Some(next) = next else {
            return (lent(None, true), place);
        };
        let l = lent(Some(place), false);
        let mut k = self.kept.lock_ok();
        k.count += 1;
        k.out.push_back(Arc::downgrade(&l));
        drop(k);
        (l, next)
    }

    /// One fewer out, of size `of`.
    fn one_fewer(&self, of: u64, back: Option<P>) {
        let mut k = self.kept.lock_ok();
        if k.of == of {
            k.count = k.count.saturating_sub(1);
            k.free.extend(back);
        }
    }

    /// Frames read since the start.
    pub(super) fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// How long the last one took to read; `None` before the first.
    pub(super) fn last(&self) -> Option<Duration> {
        let us = self.last_us.load(Ordering::Relaxed);
        (us > 0).then(|| Duration::from_micros(us))
    }

    /// None read yet, for [`last`](Self::last).
    pub(super) fn begin_anew(&self) {
        self.last_us.store(0, Ordering::Relaxed);
    }

    fn read_in(&self, took: Duration) {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let us = u64::try_from(took.as_micros()).unwrap_or(u64::MAX).max(1);
        self.last_us.store(us, Ordering::Relaxed);
    }
}

impl<P> Lent<P> {
    /// Whether it still has its frame. Never waits.
    fn there(&self) -> bool {
        !self.gone.load(Ordering::Acquire)
    }

    /// Reads the frame with `read`; false once it is gone. One reader at a time. One that
    /// couldn't be read is given up: the next receiver would wait for it as long.
    fn read(&self, read: impl FnOnce(&P) -> bool) -> bool {
        let whole = self.place.lock_ok().as_ref().is_some_and(read);
        if !whole {
            self.give_up();
        }
        whole
    }

    /// Takes its place back, unless it is being read; never waits.
    fn take_back(&self) -> Option<P> {
        let p = self.place.try_lock_ok()?.take()?;
        self.gone.store(true, Ordering::Release);
        self.from.one_fewer(self.of, None);
        Some(p)
    }

    /// The frame isn't read again: its place goes back.
    fn give_up(&self) {
        let p = self.place.lock_ok().take();
        self.gone.store(true, Ordering::Release);
        if p.is_some() {
            self.from.one_fewer(self.of, p);
        }
    }
}

impl<P> Drop for Lent<P> {
    fn drop(&mut self) {
        self.give_up();
    }
}

/// A composed program in the buffer the GPU wrote it in, for receivers to read.
pub struct ReadLater {
    pub(super) lent: Arc<Lent<Mapped>>,
    pub(super) device: wgpu::Device,
    /// How long the GPU is waited for ([`Gpu::read_wait`]).
    pub(super) wait: Duration,
    pub(super) size: (usize, usize),
    pub(super) sampling: Sampling,
}

impl idn_open_protocol::picture::SamplesLater for ReadLater {
    fn read(&self, planes: &mut [&mut [u8]]) -> bool {
        let t0 = std::time::Instant::now();
        let whole = self.lent.read(|m| {
            // Mapped only now: until the frame was sent the GPU still took it from here.
            m.map(wgpu::MapMode::Read);
            let over = || m.ready.load(Ordering::Acquire) || m.failed.load(Ordering::Acquire);
            idn_open_protocol::gpu::look_until(
                self.wait,
                idn_open_protocol::gpu::LOOK_EVERY,
                || t0.elapsed(),
                std::thread::sleep,
                || {
                    let _ = self.device.poll(wgpu::PollType::Poll);
                    over()
                },
            );
            let whole = m.ready.load(Ordering::Acquire)
                && match m.buffer.slice(..).get_mapped_range() {
                    Ok(data) => copy_program(&data, self.size, self.sampling, planes),
                    Err(_) => false,
                };
            // (One that wasn't mapped in time too: it is asked for no more. Not one that
            // couldn't be mapped at all: the GPU has failed.)
            if !m.failed.load(Ordering::Acquire) {
                m.buffer.unmap();
            }
            m.ready.store(false, Ordering::Release);
            whole
        });
        if whole {
            self.lent.from.read_in(t0.elapsed());
        }
        whole
    }

    fn there(&self) -> bool {
        self.lent.there()
    }

    fn done(&self) {
        self.lent.give_up();
    }
}

/// The program (`w` × `h`) as the GPU wrote it in `data`, each row padded to whole words of an
/// invocation, into `planes` (Y, Cb, Cr, their rows packed); false where the sizes don't fit.
fn copy_program(
    data: &[u8],
    (w, h): (usize, usize),
    sampling: Sampling,
    planes: &mut [&mut [u8]],
) -> bool {
    use idn_open_protocol::mem::copy_uncached;
    let (ys, cs) = Gpu::strides(w);
    let (yb, cb) = (ys * 4, cs * 4);
    let (cw, ch) = (Frame::chroma_width(w), sampling.chroma_height(h));
    let parts = [
        (0, w, yb, h),
        (yb * h, cw, cb, ch),
        (yb * h + cb * ch, cw, cb, ch),
    ];
    let fits = planes.len() == parts.len()
        && data.len() >= yb * h + 2 * cb * ch
        && planes
            .iter()
            .zip(&parts)
            .all(|(p, &(_, width, _, rows))| p.len() == width * rows);
    if !fits {
        return false;
    }
    for (plane, (at, width, stride, rows)) in planes.iter_mut().zip(parts) {
        if stride == width {
            copy_uncached(plane, &data[at..at + width * rows]);
            continue;
        }
        for r in 0..rows {
            let from = at + r * stride;
            copy_uncached(
                &mut plane[r * width..(r + 1) * width],
                &data[from..from + width],
            );
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Places numbered as they are made.
    fn lend(places: &Arc<Places<u32>>, made: &mut u32, place: u32) -> (Arc<Lent<u32>>, u32) {
        places.lend(place, || {
            *made += 1;
            *made
        })
    }

    /// The compositor always has a place to go on with, never one a frame is still in, and a
    /// frame given up gives its own back: no more are made than are out at once.
    #[test]
    fn a_place_comes_back_once_its_frame_is_read() {
        let places = Places::new(3);
        let (mut made, mut place) = (0, 0);
        for _ in 0..20 {
            let (frame, next) = lend(&places, &mut made, place);
            assert_ne!(next, place, "the frame is still in it");
            assert!(frame.read(|&p| p == place) && frame.there());
            place = next;
            drop(frame);
        }
        assert_eq!(made, 1, "one out, one to go on with");
    }

    /// With all of them out the oldest frame nobody reads is taken back for the newest; one
    /// being read is left alone, and so the newest is always had.
    #[test]
    fn the_oldest_unread_frame_makes_way_for_the_newest() {
        let places = Places::new(3);
        let (mut made, mut place) = (0, 0);
        let mut frames = Vec::new();
        for _ in 0..3 {
            let (f, next) = lend(&places, &mut made, place);
            frames.push(f);
            place = next;
        }
        // The first is being read all the while.
        let first = frames[0].clone();
        let was = first.read(|&p| {
            for _ in 0..4 {
                let (f, next) = lend(&places, &mut made, place);
                assert!(f.there(), "the newest");
                frames.push(f);
                place = next;
            }
            p == 0
        });
        assert!(was);
        let there: Vec<bool> = frames.iter().map(|f| f.there()).collect();
        assert_eq!(there, [true, false, false, false, false, true, true]);
        assert!(!frames[1].read(|_| true), "taken back");
        assert_eq!(made, 3, "three out, one to go on with");
    }

    /// Every one being read: the new frame is passed over, and the compositor keeps its place.
    #[test]
    fn a_frame_is_passed_over_while_all_are_read() {
        let places = Places::new(1);
        let mut made = 0;
        let (frame, next) = lend(&places, &mut made, 0);
        frame.read(|_| {
            let (f, kept) = lend(&places, &mut made, next);
            assert!(!f.there() && !f.read(|_| true));
            assert_eq!(kept, next);
            true
        });
        // Read: the next one is had again.
        drop(frame);
        assert!(lend(&places, &mut made, next).0.there());
    }

    /// A frame that couldn't be read is gone for every receiver, its place back: none waits for
    /// it again.
    #[test]
    fn a_frame_that_cannot_be_read_is_given_up() {
        let places = Places::new(2);
        let mut made = 0;
        let (frame, _) = lend(&places, &mut made, 100);
        assert!(!frame.read(|_| false));
        assert!(!frame.there() && !frame.read(|_| unreachable!("asked for again")));
        assert_eq!(places.kept.lock_ok().free, [100]);
    }

    /// How long the last reading took is said from the first one on, and no more once the
    /// readings begin anew.
    #[test]
    fn the_last_reading_is_forgotten() {
        let places = Places::<u32>::new(1);
        assert_eq!(places.last(), None);
        places.read_in(Duration::from_millis(25));
        assert_eq!(places.last(), Some(Duration::from_millis(25)));
        places.begin_anew();
        assert_eq!((places.last(), places.reads()), (None, 1));
    }

    /// A frame of the size before comes back to nowhere, and counts as none of the new ones.
    #[test]
    fn places_of_another_size_are_let_go() {
        let places = Places::new(1);
        let mut made = 0;
        let (old, _) = lend(&places, &mut made, 0);
        places.another_size();
        let (new, next) = lend(&places, &mut made, 100);
        assert!(new.there() && old.there());
        drop(old);
        assert!(places.kept.lock_ok().free.is_empty());
        drop(new);
        assert_eq!(places.kept.lock_ok().free, [100]);
        assert_ne!(next, 100);
    }

    /// How many may be out: as set, within bounds, else the usual number.
    #[test]
    fn how_many_are_out_is_a_setting() {
        assert_eq!(out_from(None), OUT);
        assert_eq!(out_from(Some(" 6 ")), 6);
        assert_eq!(
            (
                out_from(Some("0")),
                out_from(Some("99")),
                out_from(Some("x"))
            ),
            (1, 16, OUT)
        );
    }

    /// The rows come out packed from rows padded to whole words, in both chromas and at an odd
    /// size; planes of another size are refused.
    #[test]
    fn the_program_is_copied_out_row_by_row() {
        for (w, h) in [(16, 4), (10, 3)] {
            for sampling in [Sampling::S422, Sampling::S420] {
                let (ys, cs) = Gpu::strides(w);
                let (yb, cb) = (ys * 4, cs * 4);
                let (cw, ch) = (Frame::chroma_width(w), sampling.chroma_height(h));
                // Each byte says its plane and row; the padding is 255.
                let mut data = Vec::new();
                for (k, width, stride, rows) in [(0, w, yb, h), (1, cw, cb, ch), (2, cw, cb, ch)] {
                    for r in 0..rows {
                        data.extend((0..stride).map(|x| match x < width {
                            true => (k * 50 + r) as u8,
                            false => 255,
                        }));
                    }
                }
                let mut out = [vec![0; w * h], vec![0; cw * ch], vec![0; cw * ch]];
                let mut places: Vec<&mut [u8]> = out.iter_mut().map(|p| &mut p[..]).collect();
                assert!(copy_program(&data, (w, h), sampling, &mut places));
                assert!(!copy_program(&data, (w, h + 2), sampling, &mut places));
                for (k, (p, width)) in out.iter().zip([w, cw, cw]).enumerate() {
                    for (r, row) in p.chunks(width).enumerate() {
                        assert!(row.iter().all(|&v| usize::from(v) == k * 50 + r));
                    }
                }
            }
        }
    }
}
