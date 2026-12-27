//! Shared sound buffers: one channel's samples held by everything
//! that needs them, never copied to be handed on.
//!
//! A [`Samples`] is one channel of a block: shared by count, read-only once made, so a
//! copy of it is a pointer. A [`SamplePool`] hands out buffers and takes them back by
//! itself when the last holder of the [`Samples`] made from one lets go: a sender that
//! fills pooled buffers and sends them neither copies nor allocates for a block.
//!
//! ```
//! use idn_open_protocol::api::{AudioBlock, SamplePool};
//!
//! let pool = SamplePool::new(8);
//! let mut left = pool.take(480);
//! left.fill(0.25);
//! let left = pool.share(left);
//! let block = AudioBlock::shared(48_000, vec![left.clone(), left]);
//! assert_eq!(block.channels[1][0], 0.25);
//! ```

use idn_common::sync::LockOk as _;
use std::sync::{Arc, Mutex, Weak};

/// One channel's samples, shared: cloning it copies no sound, and nothing can change
/// the samples while it is held. Reads as a `[f32]`.
///
/// Made from a `Vec<f32>` without a copy (`Samples::from(vec)`), or from a pool's buffer
/// ([`SamplePool::share`]), which goes back to its pool when the last clone is dropped.
#[derive(Clone)]
pub struct Samples(Arc<Buf>);

struct Buf {
    data: Vec<f32>,
    /// The pool the buffer goes back to.
    home: Option<Weak<Shelf>>,
}

impl Drop for Buf {
    fn drop(&mut self) {
        if let Some(shelf) = self.home.take().and_then(|w| w.upgrade()) {
            shelf.put(std::mem::take(&mut self.data));
        }
    }
}

impl Samples {
    /// The samples as a buffer of one's own: this one's, taken without a copy, when
    /// nothing else holds it; a copy otherwise. (A pool's buffer taken so doesn't go
    /// back to its pool.)
    pub fn into_vec(self) -> Vec<f32> {
        match Arc::try_unwrap(self.0) {
            Ok(mut b) => {
                b.home = None;
                std::mem::take(&mut b.data)
            }
            Err(shared) => shared.data.clone(),
        }
    }

    /// Whether `a` and `b` are the same buffer (not only the same samples).
    pub fn same(a: &Samples, b: &Samples) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    /// A block's channels shared, without a copy.
    pub fn share(channels: Vec<Vec<f32>>) -> Vec<Samples> {
        channels.into_iter().map(Samples::from).collect()
    }

    /// A block's channels as buffers of one's own (see [`into_vec`](Self::into_vec)).
    pub fn into_vecs(channels: Vec<Samples>) -> Vec<Vec<f32>> {
        channels.into_iter().map(Samples::into_vec).collect()
    }
}

impl Default for Samples {
    /// No samples.
    fn default() -> Self {
        Samples::from(Vec::new())
    }
}

impl From<Vec<f32>> for Samples {
    fn from(data: Vec<f32>) -> Self {
        Samples(Arc::new(Buf { data, home: None }))
    }
}

impl From<&[f32]> for Samples {
    fn from(data: &[f32]) -> Self {
        Samples::from(data.to_vec())
    }
}

impl FromIterator<f32> for Samples {
    fn from_iter<I: IntoIterator<Item = f32>>(iter: I) -> Self {
        Samples::from(iter.into_iter().collect::<Vec<f32>>())
    }
}

impl std::ops::Deref for Samples {
    type Target = [f32];
    fn deref(&self) -> &[f32] {
        &self.0.data
    }
}

impl AsRef<[f32]> for Samples {
    fn as_ref(&self) -> &[f32] {
        &self.0.data
    }
}

impl PartialEq for Samples {
    fn eq(&self, other: &Self) -> bool {
        self.0.data == other.0.data
    }
}

impl PartialEq<Vec<f32>> for Samples {
    fn eq(&self, other: &Vec<f32>) -> bool {
        &self.0.data == other
    }
}

impl PartialEq<[f32]> for Samples {
    fn eq(&self, other: &[f32]) -> bool {
        self.0.data == other
    }
}

impl std::fmt::Debug for Samples {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.data.fmt(f)
    }
}

/// Buffers for sound, used again: [`take`](Self::take) one, fill it,
/// [`share`](Self::share) it, send it; it comes back by itself when the last holder
/// drops it.
///
/// Nobody ever waits on a pool: with no buffer free it makes one, and it keeps only so
/// many spare (the rest are freed). Cloning a pool gives another handle to the same one.
#[derive(Clone)]
pub struct SamplePool(Arc<Shelf>);

struct Shelf {
    free: Mutex<Vec<Vec<f32>>>,
    /// Spare buffers kept at most.
    keep: usize,
}

impl Shelf {
    fn put(&self, v: Vec<f32>) {
        let mut free = self.free.lock_ok();
        if free.len() < self.keep && v.capacity() > 0 {
            free.push(v);
        }
    }
}

/// A buffer of up to four times this many samples is kept whatever is asked for (a
/// block is 96 to 4800 samples a channel).
const SMALL: usize = 4800;

impl SamplePool {
    /// A pool keeping at most `keep` spare buffers: for a sender, a few blocks' worth of
    /// its channels (receivers hold a block until they have sent it).
    pub fn new(keep: usize) -> Self {
        SamplePool(Arc::new(Shelf {
            free: Mutex::new(Vec::with_capacity(keep)),
            keep,
        }))
    }

    /// A buffer of `len` samples to fill. What is in it is not said (an earlier block's
    /// samples, or zeros): write every sample.
    pub fn take(&self, len: usize) -> Vec<f32> {
        let mut v = self.spare_for(len);
        if v.len() >= len {
            v.truncate(len);
        } else {
            v.resize(len, 0.0);
        }
        v
    }

    /// As [`take`](Self::take), every sample zero.
    pub fn take_silent(&self, len: usize) -> Vec<f32> {
        let mut v = self.spare_for(len);
        v.clear();
        v.resize(len, 0.0);
        v
    }

    /// A spare buffer for `len` samples, or a new empty one. One far larger than asked
    /// for (the blocks were much longer a while ago: a burst of the longest blocks
    /// allowed left 1 MiB buffers, up to `keep` of them, held for the pool's life) is
    /// freed with every other spare: the next ones are made at the size in use now.
    fn spare_for(&self, len: usize) -> Vec<f32> {
        let mut free = self.0.free.lock_ok();
        let v = free.pop().unwrap_or_default();
        if v.capacity() > len.max(SMALL) * 4 {
            free.clear();
            return Vec::new();
        }
        v
    }

    /// `data` shared; the buffer comes back to this pool when the last clone is dropped.
    /// (Any buffer may be given, not only one of this pool's.)
    pub fn share(&self, data: Vec<f32>) -> Samples {
        Samples(Arc::new(Buf {
            data,
            home: Some(Arc::downgrade(&self.0)),
        }))
    }

    /// `channel` made `len` samples again, for `write` to fill (what is in them is not said):
    /// the same buffer, with no allocation and no lock, when nothing else holds it; else one
    /// of this pool's in its place ([`take`](Self::take), [`share`](Self::share)). For a
    /// block handed out by reference, over and over.
    pub fn refill(&self, channel: &mut Samples, len: usize, write: impl FnOnce(&mut [f32])) {
        if let Some(b) = Arc::get_mut(&mut channel.0)
            && b.data.capacity() <= len.max(SMALL) * 4
        {
            b.data.resize(len, 0.0);
            // (Sent on after all, it comes back here.)
            if b.home.is_none() {
                b.home = Some(Arc::downgrade(&self.0));
            }
            write(&mut b.data);
            return;
        }
        let mut v = self.take(len);
        write(&mut v);
        *channel = self.share(v);
    }

    /// A buffer not sent after all, given back.
    pub fn give_back(&self, data: Vec<f32>) {
        self.0.put(data);
    }

    /// The spare buffers kept now.
    pub fn spare(&self) -> usize {
        self.0.free.lock_ok().len()
    }
}

impl std::fmt::Debug for SamplePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SamplePool({} spare of {})", self.spare(), self.0.keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Buffers left by much longer blocks are not kept once short ones are asked for.
    #[test]
    fn far_larger_spares_are_freed() {
        let pool = SamplePool::new(8);
        for _ in 0..4 {
            pool.give_back(vec![0.0; 1 << 18]);
        }
        assert_eq!(pool.spare(), 4);
        let v = pool.take(480);
        assert_eq!((v.len(), pool.spare()), (480, 0));
        assert!(v.capacity() < 1 << 18);
        // One a little larger is used as it is.
        pool.give_back(vec![0.0; 9600]);
        pool.give_back(vec![0.0; 9600]);
        assert_eq!(pool.take_silent(480).capacity(), 9600);
        assert_eq!(pool.spare(), 1);
    }

    /// Sharing copies nothing: a clone is the same buffer, and a buffer wrapped keeps
    /// its address.
    #[test]
    fn shared_samples_are_not_copied() {
        let v = vec![0.5f32; 480];
        let at = v.as_ptr();
        let a = Samples::from(v);
        let b = a.clone();
        assert!(Samples::same(&a, &b));
        assert_eq!(a.as_ptr(), at);
        assert_eq!(b[479], 0.5);
        // The only holder gets its buffer back without a copy; a shared one is copied.
        let c = b.clone();
        drop(a);
        let copy = c.into_vec();
        assert_ne!(copy.as_ptr(), at);
        let own = b.into_vec();
        assert_eq!(own.as_ptr(), at);
    }

    /// A block refilled is the same buffer while only its owner holds it; sent on, the next
    /// one is another, and the one sent comes back.
    #[test]
    fn a_block_only_read_is_filled_in_place() {
        let pool = SamplePool::new(4);
        let mut s = Samples::default();
        pool.refill(&mut s, 64, |b| b.fill(1.0));
        let at = s.as_ptr();
        pool.refill(&mut s, 32, |b| b.fill(2.0));
        assert_eq!((s.as_ptr(), s.len(), s[31]), (at, 32, 2.0));
        let sent = s.clone();
        pool.refill(&mut s, 32, |b| b.fill(3.0));
        assert_ne!(s.as_ptr(), at);
        assert_eq!((sent[0], s[0]), (2.0, 3.0));
        drop(sent);
        assert_eq!(pool.spare(), 1, "back in the pool");
    }

    /// A pool's buffer comes back when the last holder drops it, and is handed out
    /// again; the pool keeps no more than it was told to and never waits.
    #[test]
    fn a_pools_buffers_come_back_and_are_used_again() {
        let pool = SamplePool::new(2);
        let mut v = pool.take(64);
        v.fill(1.0);
        let at = v.as_ptr();
        let s = pool.share(v);
        let held = s.clone();
        drop(s);
        assert_eq!(pool.spare(), 0, "still held");
        // Held elsewhere (another thread's queue): the pool makes a new one.
        let other = pool.take(64);
        assert_ne!(other.as_ptr(), at);
        std::thread::spawn(move || drop(held)).join().unwrap();
        assert_eq!(pool.spare(), 1);
        let again = pool.take(32);
        assert_eq!(again.as_ptr(), at, "the same buffer again");
        assert_eq!(again.len(), 32);
        assert_eq!(pool.take_silent(8), vec![0.0; 8]);
        // No more kept than asked.
        let many: Vec<Samples> = (0..5).map(|_| pool.share(vec![0.0; 16])).collect();
        drop(many);
        assert_eq!(pool.spare(), 2);
        // A buffer taken for one's own doesn't come back.
        let own = pool.share(vec![0.0; 16]).into_vec();
        assert_eq!(pool.spare(), 2);
        drop(own);
        // The pool gone first: its buffers are just freed.
        let last = pool.share(vec![0.0; 16]);
        drop(pool);
        drop(last);
    }
}
