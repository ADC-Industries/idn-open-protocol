//! Canvas buffers freed by the last pictures, taken again by the next: a 2160p picture
//! is about 17 MB of canvas, and allocated afresh each time it was mapped, zeroed by the
//! kernel page by page and handed back (4,300 page faults a picture; about half of a
//! receiver's CPU). Bounded: at most 64 buffers and 512 MB, let go once nothing took one
//! for a while ([`watch`]).

use idn_common::sync::LockOk as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_BUFFERS: usize = 64;
const MAX_BYTES: usize = 512 << 20;
/// Pictures' planes come back while a decoder took a buffer this recently (ms), up
/// to this many spares, from this size (bytes); a pool unused this long (ms) is let go.
const RECYCLE_WHILE: u64 = 2000;
const RECYCLE_SPARES: usize = 8;
const RECYCLE_MIN: usize = 256 << 10;
const IDLE: u64 = 5000;

pub(super) struct Pool<T> {
    free: Mutex<Vec<Vec<T>>>,
    /// When a buffer was last taken (ms since the first use).
    last_take: AtomicU64,
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

impl<T: Copy + Default> Pool<T> {
    pub(super) const fn new() -> Self {
        Pool {
            free: Mutex::new(Vec::new()),
            last_take: AtomicU64::new(0),
        }
    }

    /// A picture's plane given back by its user ([`Plane::recycle`](super::Plane::recycle)): kept for the
    /// next picture while a decoder takes buffers, so a picture's memory isn't
    /// allocated and zeroed afresh each frame (the receiver's memset);
    /// in a process that only sends, let go as before.
    pub(super) fn recycle(&self, v: Vec<T>) {
        let since = now_ms().saturating_sub(self.last_take.load(Ordering::Relaxed));
        if v.capacity() * std::mem::size_of::<T>() < RECYCLE_MIN || since > RECYCLE_WHILE {
            return;
        }
        let mut free = self.free.lock_ok();
        if free.len() < RECYCLE_SPARES {
            free.push(v);
        } else if let Some((i, _)) = free
            .iter()
            .enumerate()
            .min_by_key(|(_, k)| k.capacity())
            .filter(|(_, k)| k.capacity() < v.capacity())
        {
            // Full: a bigger one replaces the smallest, so the spares follow the
            // biggest pictures in use (a 2160p input's planes, not a preview's).
            free[i] = v;
        }
        drop(free);
        watch();
    }

    /// A buffer of `n` values (the smallest kept one that is big enough). `overwritten`:
    /// the caller writes every one of them, so a kept buffer comes as it is (what an
    /// earlier picture left: zeroing it again was the receiver's memset); else they are
    /// default values.
    pub(super) fn take(&self, n: usize, overwritten: bool) -> Vec<T> {
        self.last_take.store(now_ms(), Ordering::Relaxed);
        let found = {
            let mut free = self.free.lock_ok();
            let best = free
                .iter()
                .enumerate()
                .filter(|(_, v)| v.capacity() >= n)
                .min_by_key(|(_, v)| v.capacity())
                .map(|(i, _)| i);
            best.map(|i| free.swap_remove(i))
        };
        // None kept: new memory, zero from the system (not written over once more here).
        let Some(mut v) = found else {
            return vec![T::default(); n];
        };
        if overwritten {
            // As it is; a recycled picture's plane (its visible size) grows by its
            // padding rows, only those set.
            if v.len() >= n {
                v.truncate(n);
            } else {
                v.resize(n, T::default());
            }
        } else {
            v.clear();
            v.resize(n, T::default());
        }
        v
    }

    /// An empty buffer with room for `cap` values (the smallest kept one that has it):
    /// for values pushed one by one.
    pub(super) fn take_empty(&self, cap: usize) -> Vec<T> {
        self.last_take.store(now_ms(), Ordering::Relaxed);
        let found = {
            let mut free = self.free.lock_ok();
            let best = free
                .iter()
                .enumerate()
                .filter(|(_, v)| v.capacity() >= cap)
                .min_by_key(|(_, v)| v.capacity())
                .map(|(i, _)| i);
            best.map(|i| free.swap_remove(i))
        };
        let mut v = found.unwrap_or_else(|| Vec::with_capacity(cap));
        v.clear();
        v
    }

    /// Fills every kept buffer with `v`, and keeps `n` more of `len` values filled
    /// with it (tests: a sample the decoder leaves unwritten shows).
    #[cfg(test)]
    pub(super) fn poison(&self, v: T, n: usize, len: usize) {
        let mut free = self.free.lock_ok();
        for b in free.iter_mut() {
            b.fill(v);
        }
        for _ in 0..n {
            free.push(vec![v; len]);
        }
    }

    /// Keeps `v` for a later picture, within the bounds (the oldest go first).
    pub(super) fn give(&self, v: Vec<T>) {
        if v.capacity() == 0 {
            return;
        }
        let size = |v: &Vec<T>| v.capacity() * std::mem::size_of::<T>();
        let mut free = self.free.lock_ok();
        // Nothing decoded for a while: what is kept goes too.
        if now_ms().saturating_sub(self.last_take.load(Ordering::Relaxed)) > IDLE {
            free.clear();
            return;
        }
        free.push(v);
        while free.len() > MAX_BUFFERS || free.iter().map(size).sum::<usize>() > MAX_BYTES {
            free.remove(0);
        }
        drop(free);
        watch();
    }

    /// Lets every kept buffer go when none was taken for [`IDLE`] by `now` (as
    /// [`now_ms`]); whether that is so.
    fn let_go_idle(&self, now: u64) -> bool {
        if now.saturating_sub(self.last_take.load(Ordering::Relaxed)) <= IDLE {
            return false;
        }
        // (Freed after the lock.)
        let old = std::mem::take(&mut *self.free.lock_ok());
        drop(old);
        true
    }

    fn is_empty(&self) -> bool {
        self.free.lock_ok().is_empty()
    }
}

/// Whether the thread of [`watch`] runs.
static WATCHED: AtomicBool = AtomicBool::new(false);

/// Sees to it that kept buffers go once pictures stop: a thread, one for all pools, there
/// only while they are in use. (They went when a later buffer was handed back: after the
/// last input closed none was, and up to 512 MB a pool stayed for the program's life.)
/// Called after a buffer was kept; one atomic read while the thread runs.
fn watch() {
    if WATCHED.load(Ordering::Relaxed) || WATCHED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("idn-spare-memory".into())
        .spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(IDLE));
                let now = now_ms();
                // (Every pool asked, whatever the others say.)
                let idle = BYTES.let_go_idle(now)
                    & WORDS.let_go_idle(now)
                    & BLOCKS.let_go_idle(now)
                    & VALUES.let_go_idle(now);
                if !idle {
                    continue;
                }
                WATCHED.store(false, Ordering::Release);
                // One kept since, by a thread that still saw this one running: go on,
                // unless another was started for it.
                let empty =
                    BYTES.is_empty() && WORDS.is_empty() && BLOCKS.is_empty() && VALUES.is_empty();
                if empty || WATCHED.swap(true, Ordering::AcqRel) {
                    return;
                }
            }
        });
    if spawned.is_err() {
        WATCHED.store(false, Ordering::Release);
    }
}

pub(super) static BYTES: Pool<u8> = Pool::new();
pub(super) static WORDS: Pool<u16> = Pool::new();
/// Coefficient pictures' block tables and values ([`CoefPicture`](super::CoefPicture)).
pub(super) static BLOCKS: Pool<u32> = Pool::new();
pub(super) static VALUES: Pool<i16> = Pool::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_buffers_are_let_go() {
        let pool: Pool<u8> = Pool::new();
        let (a, b) = (pool.take(1 << 20, true), pool.take(1 << 20, true));
        pool.give(a);
        pool.recycle(b);
        assert_eq!(pool.free.lock_ok().len(), 2);
        // In use a moment ago: kept.
        let taken = pool.last_take.load(Ordering::Relaxed);
        assert!(!pool.let_go_idle(taken + IDLE));
        assert_eq!(pool.free.lock_ok().len(), 2);
        // No picture for longer: let go, with nothing handed back.
        assert!(pool.let_go_idle(taken + IDLE + 1));
        assert!(pool.is_empty());
        // And in use again as before.
        let c = pool.take(1 << 20, true);
        pool.give(c);
        assert!(!pool.is_empty());
    }

    #[test]
    fn a_new_buffer_is_default_values_of_the_length_asked() {
        let pool: Pool<u16> = Pool::new();
        assert_eq!(pool.take(1000, true), vec![0; 1000]);
        pool.give(vec![7; 2000]);
        // A kept one as it is, cut to the length; or cleared when asked.
        assert_eq!(pool.take(1000, true), vec![7; 1000]);
        pool.give(vec![7; 2000]);
        assert_eq!(pool.take(1500, false), vec![0; 1500]);
    }
}
