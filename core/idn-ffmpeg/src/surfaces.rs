//! The surfaces of an FFmpeg pool (a decoder's pictures, an encoder's inputs) as they were
//! wrapped for the application's GPU: each once, kept as long as the pool is the same.
//! One copy of the rule for when they are let go: with their pool, always before it.

use crate::ffi::BufferRef;
use ffmpeg_sys_next as ff;
use std::collections::HashMap;
use std::hash::Hash;
use std::io;

/// Surfaces kept, at most (a pool has a few dozen): over it, all are made again.
const MOST: usize = 64;

/// What was made (`T`: imported textures) of each of a pool's surfaces, by `K`.
pub(crate) struct Surfaces<K, T> {
    // (Declared before the pool: dropped before it. They share the memory of its surfaces.)
    made: HashMap<K, T>,
    /// The pool `made` is for, held: surface ids belong to it, and a new pool (a decoder
    /// switched, a new SPS) reuses them, so the cache showed the old decoder's last
    /// pictures, frozen.
    pool: Option<BufferRef>,
}

impl<K: Copy + Eq + Hash, T> Surfaces<K, T> {
    pub(crate) fn new() -> Surfaces<K, T> {
        Surfaces {
            made: HashMap::new(),
            pool: None,
        }
    }

    /// The next surfaces are of the pool `frames` (a frame's `hw_frames_ctx`): another
    /// than the last one's, what was made of that one's is let go, then that pool, and
    /// this one is held.
    ///
    /// # Safety
    /// `frames` is a live buffer reference, not null.
    pub(crate) unsafe fn of_pool(&mut self, frames: *mut ff::AVBufferRef) {
        // SAFETY: the caller's live reference; ours is live while `pool` holds it (null
        // only where making it ran out of memory: then taken as another pool).
        let same = self
            .pool
            .as_ref()
            .is_some_and(|p| unsafe { !p.0.is_null() && (*p.0).data == (*frames).data });
        if !same {
            self.made.clear();
            self.pool = None;
            // SAFETY: a new reference of our own to the caller's buffer, released by
            // `BufferRef`.
            self.pool = Some(BufferRef(unsafe { ff::av_buffer_ref(frames) }));
        }
    }

    /// What was made of the surface `key` of the pool, by `make` if it is new.
    pub(crate) fn get(&mut self, key: K, make: impl FnOnce() -> io::Result<T>) -> io::Result<&T> {
        if !self.made.contains_key(&key) {
            let t = make()?;
            if self.made.len() >= MOST {
                self.made.clear();
            }
            self.made.insert(key, t);
        }
        Ok(&self.made[&key])
    }
}

#[cfg(test)]
mod tests {
    //! With plain FFmpeg buffers as pools: no GPU needed.
    use super::*;
    use std::cell::RefCell;

    /// References there are to `b`'s buffer.
    fn held(b: &BufferRef) -> i32 {
        // SAFETY: a live reference of the test's.
        unsafe { ff::av_buffer_get_ref_count(b.0) }
    }

    fn pool() -> BufferRef {
        // SAFETY: a plain allocation, checked, released by `BufferRef`.
        let b = unsafe { ff::av_buffer_alloc(16) };
        assert!(!b.is_null());
        BufferRef(b)
    }

    /// A surface's stand-in: when dropped, notes how many hold the pool it is from.
    struct Made<'a> {
        pool: &'a BufferRef,
        gone: &'a RefCell<Vec<i32>>,
    }

    impl Drop for Made<'_> {
        fn drop(&mut self) {
            self.gone.borrow_mut().push(held(self.pool));
        }
    }

    #[test]
    fn a_surface_is_made_once_and_again_for_another_pool() {
        let (a, b) = (pool(), pool());
        let mut s: Surfaces<usize, u32> = Surfaces::new();
        // SAFETY: live references, here and below.
        unsafe { s.of_pool(a.0) };
        assert_eq!(*s.get(7, || Ok(1)).unwrap(), 1);
        unsafe { s.of_pool(a.0) };
        let kept = s.get(7, || panic!("the same surface of the same pool"));
        assert_eq!(*kept.unwrap(), 1);
        // Another reference to the same pool is the same pool.
        let a2 = BufferRef(a.new_ref());
        unsafe { s.of_pool(a2.0) };
        assert_eq!(*s.get(7, || Ok(2)).unwrap(), 1);
        // Another pool with the same surface id: not the old one's.
        unsafe { s.of_pool(b.0) };
        assert_eq!(*s.get(7, || Ok(3)).unwrap(), 3);
        // The pool in use is held, the one before let go.
        assert_eq!(
            (held(&a), held(&b)),
            (2, 2),
            "a: here twice; b: here and kept"
        );
        drop(s);
        assert_eq!(held(&b), 1);
    }

    #[test]
    fn surfaces_go_before_their_pool() {
        let (a, b) = (pool(), pool());
        let gone = RefCell::new(Vec::new());
        let made = |pool| Made { pool, gone: &gone };
        let mut s = Surfaces::new();
        // SAFETY: live references, here and below.
        unsafe { s.of_pool(a.0) };
        s.get(1usize, || Ok(made(&a))).unwrap();
        s.get(2, || Ok(made(&a))).unwrap();
        unsafe { s.of_pool(b.0) };
        assert_eq!(*gone.borrow(), [2, 2], "the old pool still held");
        assert_eq!(held(&a), 1, "then let go");
        s.get(1, || Ok(made(&b))).unwrap();
        drop(s);
        assert_eq!(*gone.borrow(), [2, 2, 2], "held at the drop too");
        assert_eq!(held(&b), 1);
    }

    #[test]
    fn a_failed_one_isnt_kept_and_the_most_is_kept_to() {
        let a = pool();
        let mut s: Surfaces<usize, usize> = Surfaces::new();
        // SAFETY: a live reference.
        unsafe { s.of_pool(a.0) };
        assert!(s.get(0, || Err(io::Error::other("no"))).is_err());
        assert!(s.made.is_empty());
        for k in 0..MOST {
            s.get(k, || Ok(k)).unwrap();
        }
        assert_eq!(s.made.len(), MOST);
        assert_eq!(*s.get(MOST, || Ok(5)).unwrap(), 5);
        assert_eq!(s.made.len(), 1);
    }
}
