//! A mutex for what a real-time thread shares with ordinary ones.
//!
//! A sound thread that waits for a plain mutex waits as long as its holder takes, and a
//! holder at normal priority can be put aside by the system in the middle of a few
//! microseconds' work, for as long as other threads have something to do: the sound thread,
//! though it may run before all of them, then stands still behind a thread that may not.
//! On Linux a [`BoostMutex`] lends its holder the priority of the highest thread waiting for
//! it (priority inheritance), for just as long as it holds: the wait is then the holder's
//! own work and nothing more. Elsewhere it is an ordinary mutex (Windows and macOS have no
//! such lock to offer here), so what takes it there must still hold it briefly and seldom.
//!
//! Like [`LockOk`](super::LockOk), it goes on after a panic in a holder: there is no
//! poisoning.

use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};

/// A mutex whose holder runs, on Linux, at the priority of the highest thread waiting for
/// it. `lock_ok` and `try_lock_ok` as [`LockOk`](super::LockOk) names them.
pub struct BoostMutex<T: ?Sized> {
    raw: raw::Raw,
    value: UnsafeCell<T>,
}

// SAFETY: as `std::sync::Mutex`: the lock gives one thread at a time the value.
unsafe impl<T: ?Sized + Send> Send for BoostMutex<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send> Sync for BoostMutex<T> {}

impl<T> BoostMutex<T> {
    pub fn new(value: T) -> Self {
        BoostMutex {
            raw: raw::Raw::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// The value, the mutex gone.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T: ?Sized> BoostMutex<T> {
    /// The guard, once no other thread holds it. (Not to be taken twice by one thread: that
    /// waits for ever, as with any mutex.)
    pub fn lock_ok(&self) -> BoostGuard<'_, T> {
        self.raw.lock();
        BoostGuard {
            m: self,
            _not_send: std::marker::PhantomData,
        }
    }

    /// The guard, or `None` while another thread holds it.
    pub fn try_lock_ok(&self) -> Option<BoostGuard<'_, T>> {
        // (Made only once the lock is taken: a guard made first and dropped let go of a
        // lock another thread held.)
        self.raw.try_lock().then(|| BoostGuard {
            m: self,
            _not_send: std::marker::PhantomData,
        })
    }

    /// The value, by a caller that has the mutex to itself.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

impl<T: Default> Default for BoostMutex<T> {
    fn default() -> Self {
        BoostMutex::new(T::default())
    }
}

impl<T: ?Sized> std::fmt::Debug for BoostMutex<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BoostMutex")
    }
}

/// A [`BoostMutex`] held; let go when dropped, by the thread that took it.
pub struct BoostGuard<'a, T: ?Sized> {
    m: &'a BoostMutex<T>,
    /// (Unlocked by the thread that locked, as the system's mutex asks.)
    _not_send: std::marker::PhantomData<*const ()>,
}

// SAFETY: a shared guard gives only `&T`.
unsafe impl<T: ?Sized + Sync> Sync for BoostGuard<'_, T> {}

impl<T: ?Sized> Deref for BoostGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the lock is held while the guard lives.
        unsafe { &*self.m.value.get() }
    }
}

impl<T: ?Sized> DerefMut for BoostGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the lock is held while the guard lives, and the guard is borrowed alone.
        unsafe { &mut *self.m.value.get() }
    }
}

impl<T: ?Sized> Drop for BoostGuard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: this thread took the lock (the guard doesn't change threads).
        unsafe { self.m.raw.unlock() }
    }
}

#[cfg(target_os = "linux")]
mod raw {
    use std::cell::UnsafeCell;

    /// A `pthread_mutex_t` with priority inheritance, at a place of its own (the system's
    /// mutex may not be moved once used).
    pub(super) struct Raw(Box<UnsafeCell<libc::pthread_mutex_t>>);

    impl Raw {
        pub(super) fn new() -> Self {
            let m = Box::new(UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER));
            // SAFETY: an attribute object of our own, made, used for the mutex's making and
            // destroyed here; the mutex is at its final place. Where the protocol isn't
            // taken (a kernel without it) the mutex is a plain one, which still locks.
            unsafe {
                let mut attr = std::mem::MaybeUninit::<libc::pthread_mutexattr_t>::uninit();
                if libc::pthread_mutexattr_init(attr.as_mut_ptr()) == 0 {
                    let boosted = libc::pthread_mutexattr_setprotocol(
                        attr.as_mut_ptr(),
                        libc::PTHREAD_PRIO_INHERIT,
                    ) == 0;
                    if boosted && libc::pthread_mutex_init(m.get(), attr.as_ptr()) != 0 {
                        // (Not made with it: the plain one it was set to above.)
                        *m.get() = libc::PTHREAD_MUTEX_INITIALIZER;
                    }
                    libc::pthread_mutexattr_destroy(attr.as_mut_ptr());
                }
            }
            Raw(m)
        }

        pub(super) fn lock(&self) {
            // SAFETY: a mutex made in `new`, alive as long as `self`. (An error is only
            // given for a lock taken twice by one thread with error checking on, or one not
            // made: neither here.)
            let r = unsafe { libc::pthread_mutex_lock(self.0.get()) };
            debug_assert_eq!(r, 0);
        }

        pub(super) fn try_lock(&self) -> bool {
            // SAFETY: as in `lock`.
            unsafe { libc::pthread_mutex_trylock(self.0.get()) == 0 }
        }

        /// # Safety
        /// The calling thread holds the lock.
        pub(super) unsafe fn unlock(&self) {
            // SAFETY: the caller's.
            let r = unsafe { libc::pthread_mutex_unlock(self.0.get()) };
            debug_assert_eq!(r, 0);
        }
    }

    impl Drop for Raw {
        fn drop(&mut self) {
            // SAFETY: nobody holds or waits for it: `self` is owned alone here.
            unsafe {
                libc::pthread_mutex_destroy(self.0.get());
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod raw {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};

    use crate::sync::{CondvarOk as _, LockOk as _};

    /// An ordinary lock: held or not, and those waiting for it.
    pub(super) struct Raw {
        held: Mutex<bool>,
        free: Condvar,
        /// Whether any thread ever waited (a let-go with nobody waiting wakes nobody).
        waited: AtomicBool,
    }

    impl Raw {
        pub(super) fn new() -> Self {
            Raw {
                held: Mutex::new(false),
                free: Condvar::new(),
                waited: AtomicBool::new(false),
            }
        }

        pub(super) fn lock(&self) {
            let mut held = self.held.lock_ok();
            while *held {
                self.waited.store(true, Ordering::Relaxed);
                held = self.free.wait_ok(held);
            }
            *held = true;
        }

        pub(super) fn try_lock(&self) -> bool {
            let Some(mut held) = self.held.try_lock_ok() else {
                return false;
            };
            !std::mem::replace(&mut *held, true)
        }

        /// # Safety
        /// The calling thread holds the lock.
        pub(super) unsafe fn unlock(&self) {
            *self.held.lock_ok() = false;
            if self.waited.load(Ordering::Relaxed) {
                self.free.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn one_thread_at_a_time_has_the_value() {
        let m = Arc::new(BoostMutex::new(0u64));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        let mut g = m.lock_ok();
                        let v = *g;
                        std::hint::spin_loop();
                        *g = v + 1;
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*m.lock_ok(), 160_000);
    }

    #[test]
    fn a_held_one_is_not_taken_by_a_try() {
        let m = Arc::new(BoostMutex::new(5));
        let g = m.lock_ok();
        let other = m.clone();
        let got = std::thread::spawn(move || other.try_lock_ok().map(|g| *g))
            .join()
            .unwrap();
        assert_eq!(got, None);
        drop(g);
        assert_eq!(m.try_lock_ok().map(|g| *g), Some(5));
    }

    #[test]
    fn it_goes_on_after_a_holder_panicked() {
        let m = Arc::new(BoostMutex::new(1));
        let other = m.clone();
        let r = std::thread::spawn(move || {
            let mut g = other.lock_ok();
            *g = 2;
            panic!("with the lock held");
        })
        .join();
        assert!(r.is_err());
        assert_eq!(*m.lock_ok(), 2);
    }

    #[test]
    fn a_waiter_gets_it_when_it_is_let_go() {
        let m = Arc::new(BoostMutex::new(Vec::new()));
        let g = m.lock_ok();
        let other = m.clone();
        let t = std::thread::spawn(move || other.lock_ok().push(2));
        std::thread::sleep(std::time::Duration::from_millis(30));
        drop(g);
        t.join().unwrap();
        m.lock_ok().push(3);
        assert_eq!(*m.lock_ok(), [2, 3]);
    }
}
