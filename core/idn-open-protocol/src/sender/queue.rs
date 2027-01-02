//! Frames on their way to a receiver: its queue (the newest picture wins), and its use of
//! this machine's rings (§E.26).

use super::*;
use crate::picture::Depth;
use idn_common::waiting::{Limit, Waited, make_room};

impl MachineRing {
    /// The control page, made on first need.
    pub(super) fn control(&mut self) -> Option<Arc<crate::machine::Control>> {
        if self.control.is_none() {
            self.control = Some(Arc::new(crate::machine::Control::create().ok()?));
            self.generation = next_generation();
        }
        self.control.clone()
    }

    /// The GPU ring replaced by `new` (`None`: let go), a new generation. Where there was one,
    /// the picture ring goes with it: the GPU slots' stamps are on the control page, which
    /// stays, so a receiver that hasn't taken the new offer yet would find the next pictures
    /// there by its old picture ring, their stamps good, and copy what its old GPU ring still
    /// has in those slots. So they aren't in that ring, and are gone for it. What was there is
    /// given back, to be dropped with the rings free.
    #[cfg(feature = "gpu")]
    pub(super) fn change_gpu(&mut self, new: Option<Arc<crate::gpu::GpuRing>>) -> OldRings {
        self.generation = next_generation();
        let old = std::mem::replace(&mut self.gpu, new);
        let pic = old.as_ref().and_then(|_| {
            self.gpu_turn = self.generation;
            self.gpu_written.clear();
            self.pic.take()
        });
        (old, pic)
    }

    /// Tells the receivers that picture `seq` is in its ring; never an older one after a
    /// newer one.
    pub(super) fn ring_the_bell(&mut self, seq: u64) {
        if seq > self.rung
            && let Some(control) = &self.control
        {
            self.rung = seq;
            control.publish(false, seq);
        }
    }
}

/// A generation no other set of rings of this program has or had: a receiver on this
/// machine may be offered several (the full picture's, a smaller size's), and answers with
/// the generation alone.
pub(super) fn next_generation() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

impl<R: std::ops::Deref<Target = MachineRings>> RingUse<R> {
    pub(super) fn new(machine: R, precise: bool) -> Self {
        {
            let mut m = machine.rings.lock_ok();
            m.users += 1;
            m.precise_users += usize::from(precise);
        }
        machine.live.store(true, Ordering::Relaxed);
        RingUse { machine, precise }
    }
}

impl<R: std::ops::Deref<Target = MachineRings>> Drop for RingUse<R> {
    fn drop(&mut self) {
        let old = {
            let mut m = self.machine.rings.lock_ok();
            m.users = m.users.saturating_sub(1);
            m.precise_users = m.precise_users.saturating_sub(usize::from(self.precise));
            (m.users == 0).then(|| {
                self.machine.live.store(false, Ordering::Relaxed);
                // Freed; a new generation, so a new set is offered as new.
                let none = MachineRing {
                    generation: next_generation(),
                    ..Default::default()
                };
                std::mem::replace(&mut *m, none)
            })
        };
        // (With the rings' lock free, which is the sound's too: their memory given back, and
        // the numbers. A receiver that came meanwhile loses a picture's number at most.)
        if old.is_some() {
            self.machine.numbers.lock_ok().1.clear();
        }
    }
}

impl<R: std::ops::Deref<Target = MachineRings>> Take<R> {
    pub(super) fn new(machine: R, gpu: Option<Depth>) -> Self {
        {
            let mut m = machine.rings.lock_ok();
            match gpu {
                Some(depth) => {
                    m.gpu_takers += 1;
                    m.gpu_takers_sixteen += usize::from(depth == Depth::Sixteen);
                }
                None => m.cpu_takers += 1,
            }
        }
        Take { machine, gpu }
    }
}

impl<R: std::ops::Deref<Target = MachineRings>> Drop for Take<R> {
    fn drop(&mut self) {
        let mut m = self.machine.rings.lock_ok();
        match self.gpu {
            Some(depth) => {
                m.gpu_takers = m.gpu_takers.saturating_sub(1);
                let sixteen = usize::from(depth == Depth::Sixteen);
                m.gpu_takers_sixteen = m.gpu_takers_sixteen.saturating_sub(sixteen);
            }
            None => m.cpu_takers = m.cpu_takers.saturating_sub(1),
        }
    }
}

impl InRing {
    pub(super) fn there(self) -> bool {
        self != InRing::No
    }
}

/// Whether `f` has a picture, in any form.
pub(super) fn has_picture(f: &MediaFrame) -> bool {
    f.width > 0 || !f.planes.is_empty() || f.hx_video.is_some()
}

/// Whether `f` has sound, in any form.
pub(super) fn has_sound(f: &MediaFrame) -> bool {
    !f.audio.is_empty() || f.hx_audio.is_some()
}

/// How long `f`'s sound plays (at least 100 µs where it has any); zero without sound.
pub(crate) fn sound_len(f: &MediaFrame) -> Duration {
    let samples = match &f.hx_audio {
        Some((_, samples, _)) => u64::from(*samples),
        None => f.audio.first().map_or(0, |c| c.len() as u64),
    };
    if !has_sound(f) {
        return Duration::ZERO;
    }
    Duration::from_micros(samples * 1_000_000 / u64::from(f.sample_rate.max(1)))
        .max(Duration::from_micros(100))
}

impl QuicQueue {
    /// Pictures waiting for the driver, at most: more only make them late (the driver
    /// skips those it sees too late).
    pub(super) const PICTURES: usize = 8;

    /// The queue, and the end the driver takes pictures from (one off `waiting` for each).
    pub(super) fn new() -> (QuicQueue, std::sync::mpsc::Receiver<QuicFrame>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = Arc::default();
        (QuicQueue { tx, waiting }, rx)
    }

    /// Queues picture `f`; false where there is no room for it. Called from one thread, the
    /// receiver's session.
    pub(super) fn send(&self, f: QuicFrame) -> bool {
        if f.msgs.is_empty() {
            return true;
        }
        if self.waiting.load(Ordering::Relaxed) >= Self::PICTURES {
            return false;
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        // (An error: the driver has ended, and the session ends at its next look.)
        self.tx.send(f).is_ok()
    }
}

impl FrameQueue {
    /// Uncompressed pictures, at most, beside the time they may wait ([`Limit::of`]).
    const VIDEO: usize = 2;
    /// HX pictures, at most; with this many frames of any kind the receiver counts as far
    /// behind.
    pub(super) const MAX: usize = 64;

    fn is_video(f: &MediaFrame) -> bool {
        !f.planes.is_empty() && f.hx_video.is_none()
    }

    /// Queues `f`, a picture (or a message on its own); returns how many pictures were
    /// dropped to make room, or `None` once the receiver's thread has ended.
    pub(super) fn push(&self, f: Arc<MediaFrame>) -> Option<u64> {
        let mut g = self.q.lock_ok();
        let (q, closed, hx_need_key) = &mut *g;
        if *closed {
            return None;
        }
        let mut dropped = 0;
        if Self::is_video(&f) {
            let now = Instant::now();
            dropped += make_room(
                q,
                Limit::of(Self::VIDEO),
                now,
                |m| Self::is_video(m).then(|| m.handed.unwrap_or(now)),
                |_| None,
            );
        }
        if q.len() >= Self::MAX
            && let Some(first) = q.iter().position(|m| m.hx_video.is_some())
        {
            // Too far behind on HX: drop the pictures before the newest queued
            // keyframe (the stream restarts there). Without one after the first picture
            // there is nothing to drop but all of them, once as many as may wait do: then
            // the next keyframe restarts. (A keyframe at the very front frees nothing: the
            // full queue would lose it and send its pictures without it, a broken picture
            // until the next keyframe.)
            let key_at = q
                .iter()
                .rposition(|m| m.hx_video.as_ref().is_some_and(|h| h.1))
                .filter(|&i| i > first);
            let hx = q.iter().filter(|m| m.hx_video.is_some()).count();
            if key_at.is_some() || hx >= Self::MAX {
                let rest = q.split_off(key_at.unwrap_or(q.len()));
                dropped += q.iter().filter(|m| m.hx_video.is_some()).count() as u64;
                q.retain(|m| m.hx_video.is_none());
                q.extend(rest);
                *hx_need_key = key_at.is_none();
            }
        }
        if let Some((_, key, _)) = &f.hx_video {
            if *key {
                *hx_need_key = false;
            } else if *hx_need_key {
                return Some(dropped + 1);
            }
        }
        if q.len() >= Self::MAX {
            // Behind by many frames that are no pictures (messages on their own): a picture
            // waiting among them goes, else the oldest of them.
            let i = q.iter().position(|m| Self::is_video(m));
            let i = i.or_else(|| q.iter().position(|m| !has_picture(m)));
            if let Some(old) = i.and_then(|i| q.remove(i)) {
                dropped += u64::from(has_picture(&old));
            }
        }
        q.push_back(f);
        self.ready.notify_one();
        Some(dropped)
    }

    /// Wakes the receiver's thread for something else than a frame (a path to open for its
    /// sound, a writer that failed): [`recv_timeout`](Self::recv_timeout) returns at once,
    /// without one. Never waits: called from the sound's thread. (Were the queue's lock held
    /// just then, by somebody pushing or by the thread itself about to wait, the wake-up
    /// could be missed, and the thread looks round at its next frame or after its 200 ms.)
    pub(super) fn poke(&self) {
        self.poked.store(true, Ordering::Release);
        let held = (0..8).find_map(|_| {
            let g = self.q.try_lock_ok();
            if g.is_none() {
                std::hint::spin_loop();
            }
            g
        });
        drop(held);
        self.ready.notify_all();
    }

    /// The receiving side is gone: nothing pushed here is ever taken.
    pub(super) fn is_closed(&self) -> bool {
        self.q.lock_ok().1
    }

    /// The pictures waiting now, compressed ones too, and how long since the oldest was
    /// handed to the sender. (What was dropped is counted with the receiver.)
    pub(super) fn waited(&self, now: Instant) -> Waited {
        let g = self.q.lock_ok();
        let mut waited = Waited::default();
        for f in g.0.iter().filter(|f| has_picture(f)) {
            waited.waiting += 1;
            let age = f
                .handed
                .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
            waited.oldest = waited.oldest.max(age);
        }
        waited
    }

    /// Whether its HX waits for a keyframe (cut for being far behind).
    pub(super) fn needs_key(&self) -> bool {
        self.q.lock_ok().2
    }

    /// Closed from the sending side (its encoder stopped): the receiver's session ends, and
    /// the receiver connects again.
    pub(super) fn close(&self) {
        let mut g = self.q.lock_ok();
        g.1 = true;
        g.0.clear();
        self.ready.notify_all();
    }

    /// Empties the queue: of `f` and what waited behind it, the newest with a picture (a
    /// source that holds still may not send another soon), or the newest if none has one;
    /// and whether HX was dropped, so that its stream must start again on a keyframe.
    pub(super) fn newest(&self, mut f: Arc<MediaFrame>) -> (Arc<MediaFrame>, bool) {
        let mut dropped_hx = false;
        let waiting = std::mem::take(&mut self.q.lock_ok().0);
        for n in waiting {
            if has_picture(&n) || !has_picture(&f) {
                dropped_hx |= f.hx_video.is_some();
                f = n;
            }
        }
        (f, dropped_hx)
    }

    /// Of picture `f`, just taken, and the uncompressed ones that wait behind it: the newest,
    /// and how many were passed over for it. What else waits stays, in its order. For a
    /// receiver whose pictures take longer to read than the source takes from one to the next:
    /// its queue is always full, and the oldest there was two pictures old before its reading
    /// began.
    pub(super) fn newest_picture(&self, f: Arc<MediaFrame>) -> (Arc<MediaFrame>, u64) {
        if !Self::is_video(&f) {
            return (f, 0);
        }
        let mut g = self.q.lock_ok();
        let q = &mut g.0;
        let last = q.iter().rposition(|m| Self::is_video(m));
        let Some(newest) = last.and_then(|i| q.remove(i)) else {
            return (f, 0);
        };
        let waiting = q.len();
        q.retain(|m| !Self::is_video(m));
        (newest, 1 + (waiting - q.len()) as u64)
    }

    /// The next frame, waited for as long as `t`; `None` too when the thread was wanted for
    /// something else ([`poke`](Self::poke)).
    pub(super) fn recv_timeout(&self, t: Duration) -> Option<Arc<MediaFrame>> {
        let mut g = self.q.lock_ok();
        let end = Instant::now() + t;
        loop {
            // (Before the frames: they come without end, and what it was wanted for is
            // looked at between two.)
            if self.poked.swap(false, Ordering::AcqRel) {
                return None;
            }
            if let Some(f) = g.0.pop_front() {
                return Some(f);
            }
            let left = end.checked_duration_since(Instant::now())?;
            g = self
                .ready
                .wait_timeout(g, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for FrameRx {
    fn drop(&mut self) {
        let mut g = self.0.q.lock_ok();
        g.1 = true;
        g.0.clear();
    }
}
